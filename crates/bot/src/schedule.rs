//! Cron, preset, and one-shot schedule parsing via `croner`, timezone offset resolution,
//! next-occurrence calculation, and deterministic FNV-1a spread jitter.

use chrono::{DateTime, FixedOffset, Local, TimeZone, Utc};
use croner::Cron;
use croner::parser::{CronParser, Seconds, Year};
use nmd_base::format::fnv_hash;
use nmd_base::id::BotAutomationId;
use nmd_protocol::bot::BotAutomationSchedule;

use crate::error::{BotError, BotResult};

/// Minimum recurring cadence (15 minutes) eligible for deterministic jitter spread.
pub const MIN_JITTER_INTERVAL_MS: u64 = 15 * 60 * 1000;

/// Maximum deterministic jitter spread in seconds (`0..=180s`) for slower recurring schedules.
pub const MAX_JITTER_SECS: u64 = 180;

/// Supported timezone specification for evaluating Cron wall-clock schedules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduleTimezone {
    Local,
    Fixed(FixedOffset),
}

/// Parses an optional timezone string (`None` / `"local"` -> host local timezone; `"UTC"` / `"Z"`
/// or `±HH:MM` / `±HHMM` -> fixed UTC offset).
pub fn parse_schedule_timezone(raw: Option<&str>) -> BotResult<ScheduleTimezone> {
    let Some(text) = raw.map(str::trim).filter(|val| !val.is_empty()) else {
        return Ok(ScheduleTimezone::Local);
    };

    if text.eq_ignore_ascii_case("local") {
        return Ok(ScheduleTimezone::Local);
    }

    if text.eq_ignore_ascii_case("utc")
        || text.eq_ignore_ascii_case("gmt")
        || text.eq_ignore_ascii_case("z")
    {
        let zero = FixedOffset::east_opt(0)
            .ok_or_else(|| BotError::Internal("UTC FixedOffset unavailable".to_string()))?;

        return Ok(ScheduleTimezone::Fixed(zero));
    }

    let stripped = text
        .strip_prefix("UTC")
        .or_else(|| text.strip_prefix("utc"))
        .or_else(|| text.strip_prefix("GMT"))
        .or_else(|| text.strip_prefix("gmt"))
        .unwrap_or(text);

    let (sign, digits) = if let Some(rest) = stripped.strip_prefix('+') {
        (1i32, rest)
    } else if let Some(rest) = stripped.strip_prefix('-') {
        (-1i32, rest)
    } else {
        return Err(BotError::InvalidInput(format!(
            "Unsupported timezone `{text}`; use local, UTC, or ±HH:MM offset"
        )));
    };

    let (hours_str, mins_str) = if let Some((h, m)) = digits.split_once(':') {
        (h, m)
    } else if digits.len() == 4 {
        (&digits[..2], &digits[2..])
    } else if digits.len() == 2 {
        (digits, "00")
    } else {
        return Err(BotError::InvalidInput(format!(
            "Invalid UTC offset `{text}`; expected ±HH:MM"
        )));
    };

    let hours: i32 = hours_str
        .parse()
        .map_err(|_| BotError::InvalidInput(format!("Invalid UTC offset hours in `{text}`")))?;

    let mins: i32 = mins_str
        .parse()
        .map_err(|_| BotError::InvalidInput(format!("Invalid UTC offset minutes in `{text}`")))?;

    if !(0..=23).contains(&hours) || !(0..=59).contains(&mins) {
        return Err(BotError::InvalidInput(format!(
            "UTC offset out of range in `{text}`"
        )));
    }

    let total_secs = sign * (hours * 3600 + mins * 60);

    let offset = FixedOffset::east_opt(total_secs)
        .ok_or_else(|| BotError::InvalidInput(format!("UTC offset out of range in `{text}`")))?;

    Ok(ScheduleTimezone::Fixed(offset))
}

/// Converts a preset or Cron schedule into a validated 5-field Unix Cron expression.
/// Returns `Ok(None)` for `BotAutomationSchedule::Once`.
pub fn schedule_to_cron_expression(schedule: &BotAutomationSchedule) -> BotResult<Option<String>> {
    match schedule {
        BotAutomationSchedule::Hourly { minute } => {
            if *minute > 59 {
                return Err(BotError::InvalidInput(format!(
                    "Hourly minute must be 0..=59, got {minute}"
                )));
            }

            Ok(Some(format!("{minute} * * * *")))
        }
        BotAutomationSchedule::Daily { hour, minute } => {
            validate_hour_minute(*hour, *minute)?;

            Ok(Some(format!("{minute} {hour} * * *")))
        }
        BotAutomationSchedule::Weekdays { hour, minute } => {
            validate_hour_minute(*hour, *minute)?;

            Ok(Some(format!("{minute} {hour} * * 1-5")))
        }
        BotAutomationSchedule::Weekly {
            day_of_week,
            hour,
            minute,
        } => {
            if *day_of_week > 6 {
                return Err(BotError::InvalidInput(format!(
                    "Weekly day_of_week must be 0..=6 (Sun..Sat), got {day_of_week}"
                )));
            }

            validate_hour_minute(*hour, *minute)?;

            Ok(Some(format!("{minute} {hour} * * {day_of_week}")))
        }
        BotAutomationSchedule::Cron { expression } => {
            let trimmed = expression.trim();

            if trimmed.is_empty() {
                return Err(BotError::InvalidInput(
                    "Cron expression cannot be empty".to_string(),
                ));
            }

            Ok(Some(trimmed.to_string()))
        }
        BotAutomationSchedule::Once { run_at_ms } => {
            if *run_at_ms == 0 {
                return Err(BotError::InvalidInput(
                    "One-shot reminder timestamp must be positive".to_string(),
                ));
            }

            Ok(None)
        }
    }
}

fn validate_hour_minute(hour: u8, minute: u8) -> BotResult<()> {
    if hour > 23 {
        return Err(BotError::InvalidInput(format!(
            "Hour must be 0..=23, got {hour}"
        )));
    }

    if minute > 59 {
        return Err(BotError::InvalidInput(format!(
            "Minute must be 0..=59, got {minute}"
        )));
    }

    Ok(())
}

/// Parses a strict 5-field Unix Cron expression (disallowing seconds and year fields).
pub fn parse_strict_5field_cron(expression: &str) -> BotResult<Cron> {
    let parser = CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        .build();

    parser.parse(expression.trim()).map_err(|err| {
        BotError::InvalidInput(format!("Invalid 5-field cron `{expression}`: {err}"))
    })
}

/// Validates a schedule and optional timezone without requiring a current clock reading.
pub fn validate_schedule(
    schedule: &BotAutomationSchedule,
    timezone: Option<&str>,
) -> BotResult<()> {
    let _ = parse_schedule_timezone(timezone)?;

    if let Some(expr) = schedule_to_cron_expression(schedule)? {
        let _ = parse_strict_5field_cron(&expr)?;
    }

    Ok(())
}

/// Computes deterministic per-automation jitter in milliseconds using FNV-1a (`0..=180s`).
/// One-shot reminders and frequent schedules (< 15 minutes apart) always use zero jitter.
pub fn compute_deterministic_jitter_ms(
    automation_id: &BotAutomationId,
    schedule: &BotAutomationSchedule,
    base_next_ms: u64,
    following_ms: Option<u64>,
) -> u64 {
    if schedule.is_once() {
        return 0;
    }

    let qualifies = following_ms
        .is_some_and(|next2| next2.saturating_sub(base_next_ms) >= MIN_JITTER_INTERVAL_MS);

    if !qualifies {
        return 0;
    }

    let digest = fnv_hash(automation_id.as_str().as_bytes());
    let jitter_secs = digest % (MAX_JITTER_SECS + 1);

    jitter_secs * 1000
}

/// Computes the next fire timestamp (in Unix epoch milliseconds) strictly after `after_ms`.
/// For `Once { run_at_ms }`, returns `Some(run_at_ms)` when `run_at_ms > after_ms` and `None`
/// once that timestamp has passed.
pub fn compute_next_run_at_ms(
    automation_id: &BotAutomationId,
    schedule: &BotAutomationSchedule,
    timezone: Option<&str>,
    after_ms: u64,
) -> BotResult<Option<u64>> {
    if let BotAutomationSchedule::Once { run_at_ms } = schedule {
        if *run_at_ms == 0 {
            return Err(BotError::InvalidInput(
                "One-shot reminder timestamp must be positive".to_string(),
            ));
        }

        return Ok((*run_at_ms > after_ms).then_some(*run_at_ms));
    }

    let tz = parse_schedule_timezone(timezone)?;

    let Some(expr) = schedule_to_cron_expression(schedule)? else {
        return Ok(None);
    };

    let cron = parse_strict_5field_cron(&expr)?;

    let after_utc = DateTime::<Utc>::from_timestamp_millis(after_ms as i64)
        .ok_or_else(|| BotError::InvalidInput(format!("Timestamp out of range: {after_ms}")))?;

    let (next1_ms, next2_ms) = match tz {
        ScheduleTimezone::Local => {
            let local_dt = after_utc.with_timezone(&Local);

            find_two_occurrences(&cron, &local_dt)?
        }
        ScheduleTimezone::Fixed(offset) => {
            let fixed_dt = offset.from_utc_datetime(&after_utc.naive_utc());

            find_two_occurrences(&cron, &fixed_dt)?
        }
    };

    let jitter_ms = compute_deterministic_jitter_ms(automation_id, schedule, next1_ms, next2_ms);

    Ok(Some(next1_ms.saturating_add(jitter_ms)))
}

fn find_two_occurrences<Tz: TimeZone>(
    cron: &Cron,
    after: &DateTime<Tz>,
) -> BotResult<(u64, Option<u64>)>
where
    Tz::Offset: Copy,
{
    let next1 = cron.find_next_occurrence(after, false).map_err(|err| {
        BotError::InvalidInput(format!("Failed to compute next cron occurrence: {err}"))
    })?;

    let next2 = cron.find_next_occurrence(&next1, false).ok();

    let next1_ms = u64::try_from(next1.timestamp_millis())
        .map_err(|_| BotError::InvalidInput("Negative next occurrence timestamp".to_string()))?;

    let next2_ms = next2.and_then(|dt| u64::try_from(dt.timestamp_millis()).ok());

    Ok((next1_ms, next2_ms))
}

/// Returns a concise human-readable description of a Bot automation schedule.
pub fn describe_schedule(schedule: &BotAutomationSchedule) -> String {
    match schedule {
        BotAutomationSchedule::Hourly { minute } => format!("Hourly at :{minute:02}"),
        BotAutomationSchedule::Daily { hour, minute } => format!("Daily at {hour:02}:{minute:02}"),
        BotAutomationSchedule::Weekdays { hour, minute } => {
            format!("Weekdays at {hour:02}:{minute:02}")
        }
        BotAutomationSchedule::Weekly {
            day_of_week,
            hour,
            minute,
        } => {
            let day = match day_of_week {
                0 => "Sun",
                1 => "Mon",
                2 => "Tue",
                3 => "Wed",
                4 => "Thu",
                5 => "Fri",
                6 => "Sat",
                _ => "?",
            };

            format!("Weekly ({day}) at {hour:02}:{minute:02}")
        }
        BotAutomationSchedule::Cron { expression } => {
            if let Ok(cron) = parse_strict_5field_cron(expression) {
                cron.describe()
            } else {
                expression.trim().to_string()
            }
        }
        BotAutomationSchedule::Once { .. } => "One-shot reminder".to_string(),
    }
}
