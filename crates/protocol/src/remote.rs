//! Minimal remote device and push-notification classification enums shared across storage,
//! chat runtime events, and the v3 remote control protocol.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteDevicePlatform {
    Ios,
    Ipados,
    Macos,
    Windows,
    Linux,
    Web,
    #[default]
    Other,
}

impl RemoteDevicePlatform {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ios => "ios",
            Self::Ipados => "ipados",
            Self::Macos => "macos",
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::Web => "web",
            Self::Other => "other",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "ios" => Self::Ios,
            "ipados" => Self::Ipados,
            "macos" => Self::Macos,
            "windows" => Self::Windows,
            "linux" => Self::Linux,
            "web" => Self::Web,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemotePushKind {
    TurnFinished,
    TurnFailed,
    ApprovalNeeded,
    QuestionAsked,
    ArtifactReviewNeeded,
}

impl RemotePushKind {
    pub const ALL: [Self; 5] = [
        Self::TurnFinished,
        Self::TurnFailed,
        Self::ApprovalNeeded,
        Self::QuestionAsked,
        Self::ArtifactReviewNeeded,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemotePushEnvironment {
    Sandbox,
    Production,
}

impl RemotePushEnvironment {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sandbox => "sandbox",
            Self::Production => "production",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "sandbox" => Some(Self::Sandbox),
            "production" => Some(Self::Production),
            _ => None,
        }
    }
}

pub const MINUTES_PER_DAY: u16 = 24 * 60;
pub const DEFAULT_QUIET_HOURS_START_MINUTE: u16 = 23 * 60;
pub const DEFAULT_QUIET_HOURS_END_MINUTE: u16 = 8 * 60;

/// Bitmask flags for days of the week (`bit 0 = Monday` .. `bit 6 = Sunday`).
pub const QUIET_HOURS_WEEKDAY_MON: u8 = 1 << 0;

pub const QUIET_HOURS_WEEKDAY_TUE: u8 = 1 << 1;
pub const QUIET_HOURS_WEEKDAY_WED: u8 = 1 << 2;
pub const QUIET_HOURS_WEEKDAY_THU: u8 = 1 << 3;
pub const QUIET_HOURS_WEEKDAY_FRI: u8 = 1 << 4;
pub const QUIET_HOURS_WEEKDAY_SAT: u8 = 1 << 5;
pub const QUIET_HOURS_WEEKDAY_SUN: u8 = 1 << 6;
pub const QUIET_HOURS_WEEKDAYS_ALL: u8 = 0b0111_1111;

pub const QUIET_HOURS_WEEKDAYS_WORKDAYS: u8 = QUIET_HOURS_WEEKDAY_MON
    | QUIET_HOURS_WEEKDAY_TUE
    | QUIET_HOURS_WEEKDAY_WED
    | QUIET_HOURS_WEEKDAY_THU
    | QUIET_HOURS_WEEKDAY_FRI;

pub const QUIET_HOURS_WEEKDAYS_WEEKENDS: u8 = QUIET_HOURS_WEEKDAY_SAT | QUIET_HOURS_WEEKDAY_SUN;

pub const fn clamp_minute_of_day(minute: u16) -> u16 {
    if minute >= MINUTES_PER_DAY {
        MINUTES_PER_DAY - 1
    } else {
        minute
    }
}

pub const fn normalize_weekday_mask(mask: u8) -> u8 {
    mask & QUIET_HOURS_WEEKDAYS_ALL
}

/// Formats a minute-of-day value (`0..1440`) as 24-hour `HH:MM`.
pub fn format_time_of_day(minute_of_day: u16) -> String {
    let clamped = clamp_minute_of_day(minute_of_day);

    format!("{:02}:{:02}", clamped / 60, clamped % 60)
}

/// Parses a 24-hour minute-precision time string into minutes since midnight (`0..1440`).
///
/// Accepts `HH:MM`, `H:MM`, full-width `HH：MM` / `H：MM`, and compact 4-digit `HHMM`.
pub fn parse_time_of_day(raw: &str) -> Option<u16> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return None;
    }

    let (hour_str, minute_str) = if let Some(pair) = trimmed.split_once(':') {
        pair
    } else if let Some(pair) = trimmed.split_once('：') {
        pair
    } else if trimmed.len() == 4 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        trimmed.split_at(2)
    } else {
        return None;
    };

    if !(1..=2).contains(&hour_str.len())
        || minute_str.len() != 2
        || !hour_str.bytes().all(|b| b.is_ascii_digit())
        || !minute_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }

    let hour: u16 = hour_str.parse().ok()?;
    let minute: u16 = minute_str.parse().ok()?;

    if hour >= 24 || minute >= 60 {
        return None;
    }

    Some(hour * 60 + minute)
}

fn default_quiet_hours_start_minute() -> u16 {
    DEFAULT_QUIET_HOURS_START_MINUTE
}

fn default_quiet_hours_end_minute() -> u16 {
    DEFAULT_QUIET_HOURS_END_MINUTE
}

fn default_quiet_hours_weekdays() -> u8 {
    QUIET_HOURS_WEEKDAYS_ALL
}

/// Host-local Do Not Disturb schedule suppressing outbound mobile push notifications.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MobilePushQuietHours {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_quiet_hours_start_minute")]
    pub start_minute: u16,
    #[serde(default = "default_quiet_hours_end_minute")]
    pub end_minute: u16,
    #[serde(default = "default_quiet_hours_weekdays")]
    pub weekdays: u8,
}

impl Default for MobilePushQuietHours {
    fn default() -> Self {
        Self {
            enabled: false,
            start_minute: DEFAULT_QUIET_HOURS_START_MINUTE,
            end_minute: DEFAULT_QUIET_HOURS_END_MINUTE,
            weekdays: QUIET_HOURS_WEEKDAYS_ALL,
        }
    }
}

impl MobilePushQuietHours {
    pub const fn normalized(self) -> Self {
        Self {
            enabled: self.enabled,
            start_minute: clamp_minute_of_day(self.start_minute),
            end_minute: clamp_minute_of_day(self.end_minute),
            weekdays: normalize_weekday_mask(self.weekdays),
        }
    }

    pub const fn is_cross_midnight(self) -> bool {
        clamp_minute_of_day(self.start_minute) > clamp_minute_of_day(self.end_minute)
    }

    pub const fn has_same_start_and_end(self) -> bool {
        clamp_minute_of_day(self.start_minute) == clamp_minute_of_day(self.end_minute)
    }

    pub const fn has_any_weekday(self) -> bool {
        normalize_weekday_mask(self.weekdays) != 0
    }

    pub const fn has_weekday(self, day_index_from_monday: u8) -> bool {
        let bit = 1u8 << (day_index_from_monday % 7);

        (normalize_weekday_mask(self.weekdays) & bit) != 0
    }

    pub const fn toggled_weekdays(self, day_index_from_monday: u8) -> u8 {
        let bit = 1u8 << (day_index_from_monday % 7);

        normalize_weekday_mask(self.weekdays) ^ bit
    }

    /// Evaluates whether mobile push notifications should be suppressed at the given local
    /// `(day_index_from_monday, minute_of_day)` where `0 = Monday .. 6 = Sunday` and
    /// `minute_of_day` is in `0..1440`.
    ///
    /// Uses half-open `[start, end)` semantics. For overnight schedules (`start > end`), the
    /// post-midnight segment (`now < end`) belongs to the previous weekday's schedule so a
    /// Friday-night quiet window remains active through Saturday morning until `end`.
    pub const fn is_active_at(self, day_index_from_monday: u8, minute_of_day: u16) -> bool {
        let cfg = self.normalized();

        if !cfg.enabled || cfg.start_minute == cfg.end_minute || cfg.weekdays == 0 {
            return false;
        }

        let now = minute_of_day % MINUTES_PER_DAY;
        let today = day_index_from_monday % 7;

        if cfg.start_minute < cfg.end_minute {
            cfg.has_weekday(today) && now >= cfg.start_minute && now < cfg.end_minute
        } else if now >= cfg.start_minute {
            cfg.has_weekday(today)
        } else if now < cfg.end_minute {
            let yesterday = (today + 6) % 7;

            cfg.has_weekday(yesterday)
        } else {
            false
        }
    }

    pub fn apply_patch(&mut self, patch: MobilePushQuietHoursPatch) {
        if let Some(enabled) = patch.enabled {
            self.enabled = enabled;
        }

        if let Some(start_minute) = patch.start_minute {
            self.start_minute = clamp_minute_of_day(start_minute);
        }

        if let Some(end_minute) = patch.end_minute {
            self.end_minute = clamp_minute_of_day(end_minute);
        }

        if let Some(weekdays) = patch.weekdays {
            self.weekdays = normalize_weekday_mask(weekdays);
        }

        *self = self.normalized();
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MobilePushQuietHoursPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_minute: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_minute: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekdays: Option<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_minute_precision_times() {
        assert_eq!(parse_time_of_day("00:00"), Some(0));
        assert_eq!(parse_time_of_day("08:05"), Some(8 * 60 + 5));
        assert_eq!(parse_time_of_day("8:05"), Some(8 * 60 + 5));
        assert_eq!(parse_time_of_day(" 22:45 "), Some(22 * 60 + 45));
        assert_eq!(parse_time_of_day("23：59"), Some(23 * 60 + 59));
        assert_eq!(parse_time_of_day("0715"), Some(7 * 60 + 15));

        assert_eq!(parse_time_of_day(""), None);
        assert_eq!(parse_time_of_day("24:00"), None);
        assert_eq!(parse_time_of_day("12:60"), None);
        assert_eq!(parse_time_of_day("8:5"), None);
        assert_eq!(parse_time_of_day("99:99"), None);
        assert_eq!(parse_time_of_day("abc"), None);

        assert_eq!(format_time_of_day(0), "00:00");
        assert_eq!(format_time_of_day(8 * 60 + 5), "08:05");
        assert_eq!(format_time_of_day(23 * 60 + 59), "23:59");
        assert_eq!(format_time_of_day(9999), "23:59");
    }

    #[test]
    fn quiet_hours_disabled_equal_bounds_or_empty_weekdays_never_activates() {
        let disabled = MobilePushQuietHours::default();

        assert!(!disabled.is_active_at(0, 23 * 60 + 30));

        let equal = MobilePushQuietHours {
            enabled: true,
            start_minute: 23 * 60,
            end_minute: 23 * 60,
            weekdays: QUIET_HOURS_WEEKDAYS_ALL,
        };

        assert!(!equal.is_active_at(0, 23 * 60));
        assert!(!equal.is_active_at(0, 0));

        let no_days = MobilePushQuietHours {
            enabled: true,
            start_minute: 23 * 60,
            end_minute: 8 * 60,
            weekdays: 0,
        };

        assert!(!no_days.is_active_at(0, 23 * 60 + 15));
    }

    #[test]
    fn quiet_hours_same_day_respects_half_open_bounds_and_weekdays() {
        let cfg = MobilePushQuietHours {
            enabled: true,
            start_minute: 9 * 60 + 15,
            end_minute: 18 * 60 + 30,
            weekdays: QUIET_HOURS_WEEKDAYS_WORKDAYS,
        };

        // Monday (0): active in [09:15, 18:30)
        assert!(!cfg.is_active_at(0, 9 * 60 + 14));
        assert!(cfg.is_active_at(0, 9 * 60 + 15));
        assert!(cfg.is_active_at(0, 18 * 60 + 29));
        assert!(!cfg.is_active_at(0, 18 * 60 + 30));

        // Saturday (5) & Sunday (6): inactive
        assert!(!cfg.is_active_at(5, 12 * 60));
        assert!(!cfg.is_active_at(6, 12 * 60));
    }

    #[test]
    fn quiet_hours_overnight_attributes_post_midnight_segment_to_start_weekday() {
        // Workdays (Mon..Fri) 22:45 -> 07:15
        let cfg = MobilePushQuietHours {
            enabled: true,
            start_minute: 22 * 60 + 45,
            end_minute: 7 * 60 + 15,
            weekdays: QUIET_HOURS_WEEKDAYS_WORKDAYS,
        };

        // Friday (4) 22:44 -> inactive; 22:45 -> active
        assert!(!cfg.is_active_at(4, 22 * 60 + 44));
        assert!(cfg.is_active_at(4, 22 * 60 + 45));

        // Saturday (5) 00:00..07:14 belongs to Friday night -> active; 07:15 -> inactive
        assert!(cfg.is_active_at(5, 0));
        assert!(cfg.is_active_at(5, 7 * 60 + 14));
        assert!(!cfg.is_active_at(5, 7 * 60 + 15));

        // Saturday (5) 23:00 -> inactive (Saturday not selected)
        assert!(!cfg.is_active_at(5, 23 * 60));

        // Sunday (6) 03:00 -> inactive (yesterday was Saturday)
        assert!(!cfg.is_active_at(6, 3 * 60));

        // Monday (0) 03:00 -> inactive (yesterday was Sunday)
        assert!(!cfg.is_active_at(0, 3 * 60));

        // Monday (0) 22:45 -> active (Monday is selected)
        assert!(cfg.is_active_at(0, 22 * 60 + 45));

        // Tuesday (1) 06:00 -> active (yesterday was Monday)
        assert!(cfg.is_active_at(1, 6 * 60));
    }

    #[test]
    fn quiet_hours_patch_clamps_out_of_range_values() {
        let mut cfg = MobilePushQuietHours::default();

        cfg.apply_patch(MobilePushQuietHoursPatch {
            enabled: Some(true),
            start_minute: Some(2000),
            end_minute: Some(45),
            weekdays: Some(0xFF),
        });

        assert!(cfg.enabled);
        assert_eq!(cfg.start_minute, MINUTES_PER_DAY - 1);
        assert_eq!(cfg.end_minute, 45);
        assert_eq!(cfg.weekdays, QUIET_HOURS_WEEKDAYS_ALL);
    }
}
