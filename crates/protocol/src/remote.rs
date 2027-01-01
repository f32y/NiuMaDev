//! Minimal remote device and push-notification classification enums shared across storage,
//! chat runtime events, and the v3 remote control protocol.

use nmd_base::{define_update, impl_str_enum};
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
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

impl_str_enum!(RemoteDevicePlatform, parse => Other {
    Ios => "ios",
    Ipados => "ipados",
    Macos => "macos",
    Windows => "windows",
    Linux => "linux",
    Web => "web",
    Other => "other",
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RemotePushType {
    TurnFinished,
    TurnFailed,
    ApprovalNeeded,
    QuestionAsked,
    ArtifactReviewNeeded,
}

impl RemotePushType {
    pub const ALL: [Self; 5] = [
        Self::TurnFinished,
        Self::TurnFailed,
        Self::ApprovalNeeded,
        Self::QuestionAsked,
        Self::ArtifactReviewNeeded,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum RemotePushEnvironment {
    Sandbox,
    Production,
}

impl_str_enum!(RemotePushEnvironment, parse => Option {
    Sandbox => "sandbox",
    Production => "production",
});

/// Individual in-app capability scopes granted to a paired remote device.
///
/// Personal devices default to all active in-app scopes ([`RemoteCapabilityScopes::personal_default`]),
/// and individual devices can be switched to read-only observation at any time.
/// `TerminalRead` and `TerminalExec` are reserved for future interactive PTY support.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RemoteCapabilityScope {
    ChatControl,
    BotControl,
    WorkspaceFsRead,
    WorkspaceFsWrite,
    WorkbenchAdmin,
    TerminalRead,
    TerminalExec,
}

impl RemoteCapabilityScope {
    pub const ALL: [Self; 7] = [
        Self::ChatControl,
        Self::BotControl,
        Self::WorkspaceFsRead,
        Self::WorkspaceFsWrite,
        Self::WorkbenchAdmin,
        Self::TerminalRead,
        Self::TerminalExec,
    ];

    pub const fn bit(self) -> u32 {
        match self {
            Self::ChatControl => 1 << 0,
            Self::BotControl => 1 << 1,
            Self::WorkspaceFsRead => 1 << 2,
            Self::WorkspaceFsWrite => 1 << 3,
            Self::WorkbenchAdmin => 1 << 4,
            Self::TerminalRead => 1 << 5,
            Self::TerminalExec => 1 << 6,
        }
    }
}

impl_str_enum!(RemoteCapabilityScope, parse => Option {
    ChatControl => "chat_control",
    BotControl => "bot_control",
    WorkspaceFsRead => "workspace_fs_read",
    WorkspaceFsWrite => "workspace_fs_write",
    WorkbenchAdmin => "workbench_admin",
    TerminalRead => "terminal_read",
    TerminalExec => "terminal_exec",
});

/// Bitmask set of [`RemoteCapabilityScope`] values granted to a paired remote device.
///
/// Serializes as a deterministic JSON array of snake_case scope names and ignores unknown
/// future scope names on deserialization for forward compatibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[cfg_attr(feature = "schemars", schemars(with = "Vec<RemoteCapabilityScope>"))]
pub struct RemoteCapabilityScopes(u32);

impl RemoteCapabilityScopes {
    const ALL_KNOWN_MASK: u32 = RemoteCapabilityScope::ChatControl.bit()
        | RemoteCapabilityScope::BotControl.bit()
        | RemoteCapabilityScope::WorkspaceFsRead.bit()
        | RemoteCapabilityScope::WorkspaceFsWrite.bit()
        | RemoteCapabilityScope::WorkbenchAdmin.bit()
        | RemoteCapabilityScope::TerminalRead.bit()
        | RemoteCapabilityScope::TerminalExec.bit();

    const PERSONAL_DEFAULT_MASK: u32 = RemoteCapabilityScope::ChatControl.bit()
        | RemoteCapabilityScope::BotControl.bit()
        | RemoteCapabilityScope::WorkspaceFsRead.bit()
        | RemoteCapabilityScope::WorkspaceFsWrite.bit()
        | RemoteCapabilityScope::WorkbenchAdmin.bit();

    /// Read-only observation: allows listing, viewing, and attaching to live streams without mutations.
    pub const fn read_only() -> Self {
        Self(0)
    }

    /// Default full in-app control set for personal devices (excludes reserved future PTY bits).
    pub const fn personal_default() -> Self {
        Self(Self::PERSONAL_DEFAULT_MASK)
    }

    pub const fn from_bits_truncate(bits: u32) -> Self {
        Self(bits & Self::ALL_KNOWN_MASK)
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn is_read_only(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, scope: RemoteCapabilityScope) -> bool {
        (self.0 & scope.bit()) != 0
    }

    #[must_use]
    pub const fn with(self, scope: RemoteCapabilityScope) -> Self {
        Self(self.0 | scope.bit())
    }

    #[must_use]
    pub const fn without(self, scope: RemoteCapabilityScope) -> Self {
        Self(self.0 & !scope.bit())
    }

    pub fn to_vec(self) -> Vec<RemoteCapabilityScope> {
        RemoteCapabilityScope::ALL
            .into_iter()
            .filter(|&scope| self.contains(scope))
            .collect()
    }
}

impl Default for RemoteCapabilityScopes {
    fn default() -> Self {
        Self::personal_default()
    }
}

impl Serialize for RemoteCapabilityScopes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_vec().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RemoteCapabilityScopes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let names = Vec::<String>::deserialize(deserializer)?;
        let mut mask = 0u32;

        for name in names {
            if let Some(scope) = RemoteCapabilityScope::parse(&name) {
                mask |= scope.bit();
            }
        }

        Ok(Self::from_bits_truncate(mask))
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
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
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
}

define_update! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct MobilePushQuietHoursUpdate for MobilePushQuietHours
    => |this| {
        *this = this.normalized();
    } {
        pub enabled: opt bool,
        pub start_minute: opt u16 => clamp_minute_of_day,
        pub end_minute: opt u16 => clamp_minute_of_day,
        pub weekdays: opt u8 => normalize_weekday_mask,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn capability_scopes_roundtrip_and_ignore_unknown_future_names() {
        let default_scopes = RemoteCapabilityScopes::personal_default();
        assert!(default_scopes.contains(RemoteCapabilityScope::ChatControl));
        assert!(default_scopes.contains(RemoteCapabilityScope::BotControl));
        assert!(default_scopes.contains(RemoteCapabilityScope::WorkspaceFsRead));
        assert!(default_scopes.contains(RemoteCapabilityScope::WorkspaceFsWrite));
        assert!(default_scopes.contains(RemoteCapabilityScope::WorkbenchAdmin));
        assert!(!default_scopes.contains(RemoteCapabilityScope::TerminalRead));
        assert!(!default_scopes.contains(RemoteCapabilityScope::TerminalExec));

        let read_only = RemoteCapabilityScopes::read_only();
        assert!(read_only.is_read_only());
        assert!(!read_only.contains(RemoteCapabilityScope::ChatControl));

        let with_pty = read_only
            .with(RemoteCapabilityScope::TerminalRead)
            .with(RemoteCapabilityScope::TerminalExec);
        assert!(with_pty.contains(RemoteCapabilityScope::TerminalRead));
        assert!(with_pty.contains(RemoteCapabilityScope::TerminalExec));

        let json = serde_json::to_string(&default_scopes).expect("serialize scopes");
        let parsed: RemoteCapabilityScopes = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, default_scopes);

        // Forward compatibility: unknown future scope names are silently ignored.
        let forward: RemoteCapabilityScopes =
            serde_json::from_str(r#"["chat_control", "future_unknown_scope", "terminal_read"]"#)
                .expect("deserialize with unknown scope");
        assert!(forward.contains(RemoteCapabilityScope::ChatControl));
        assert!(forward.contains(RemoteCapabilityScope::TerminalRead));
        assert!(!forward.contains(RemoteCapabilityScope::WorkbenchAdmin));
    }
}
