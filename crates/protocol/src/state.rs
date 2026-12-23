//! Shared UI typography bounds, frame-rate limit, chat width, update channel, and font-family
//! normalization helpers shared across chat UI, terminal config, updater, and storage preferences.

use std::collections::HashSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub const CHAT_FONT_SIZE_MIN: f32 = 10.0;
pub const CHAT_FONT_SIZE_MAX: f32 = 24.0;
pub const CHAT_FONT_SIZE_DEFAULT: f32 = 14.0;
pub const CHAT_FONT_SIZE_STEP: f32 = 0.5;

pub const TRANSCRIPT_FONT_SIZE_MIN: f32 = CHAT_FONT_SIZE_MIN;
pub const TRANSCRIPT_FONT_SIZE_MAX: f32 = CHAT_FONT_SIZE_MAX;
pub const TRANSCRIPT_FONT_SIZE_DEFAULT: f32 = CHAT_FONT_SIZE_DEFAULT;
pub const TRANSCRIPT_FONT_SIZE_STEP: f32 = CHAT_FONT_SIZE_STEP;

pub const MAX_FONT_FAMILY_LENGTH: usize = 240;

pub const CHAT_WIDTH_COMFORTABLE_PX: u32 = 768;
pub const CHAT_WIDTH_WIDE_PX: u32 = 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FrameRateLimit {
    #[default]
    #[serde(rename = "vsync")]
    Vsync,
    #[serde(rename = "144")]
    Fps144,
    #[serde(rename = "120")]
    Fps120,
    #[serde(rename = "60")]
    Fps60,
    #[serde(rename = "30")]
    Fps30,
}

impl FrameRateLimit {
    pub const ALL: &'static [Self] = &[
        Self::Vsync,
        Self::Fps144,
        Self::Fps120,
        Self::Fps60,
        Self::Fps30,
    ];

    pub fn frame_interval(self, display_refresh_interval: Option<Duration>) -> Duration {
        match self {
            Self::Vsync => display_refresh_interval
                .unwrap_or(Duration::from_micros(16_667))
                .clamp(Duration::from_millis(4), Duration::from_millis(33)),
            Self::Fps144 => Duration::from_micros(6_944),
            Self::Fps120 => Duration::from_micros(8_333),
            Self::Fps60 => Duration::from_micros(16_667),
            Self::Fps30 => Duration::from_micros(33_333),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatWidthPreference {
    #[default]
    Comfortable,
    Wide,
    Full,
}

impl ChatWidthPreference {
    /// Returns the content column max width in pixels, or `None` for unconstrained full width.
    pub const fn max_width_px(self) -> Option<u32> {
        match self {
            Self::Comfortable => Some(CHAT_WIDTH_COMFORTABLE_PX),
            Self::Wide => Some(CHAT_WIDTH_WIDE_PX),
            Self::Full => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Nightly,
}

fn sanitize_font_token(raw_token: &str) -> String {
    let mut stripped = String::with_capacity(raw_token.len());

    for ch in raw_token.chars() {
        let code = ch as u32;

        if code < 0x20 || code == 0x7f {
            continue;
        }

        if matches!(ch, ';' | '{' | '}' | '\\' | '<' | '>' | '\'' | '"') {
            continue;
        }

        stripped.push(ch);
    }

    let mut collapsed = String::with_capacity(stripped.len());
    let mut last_space = true;

    for ch in stripped.trim().chars() {
        if ch.is_whitespace() {
            if !last_space {
                collapsed.push(' ');

                last_space = true;
            }
        } else {
            collapsed.push(ch);

            last_space = false;
        }
    }

    collapsed.trim().to_string()
}

pub fn normalize_font_family_preference(raw: Option<&str>) -> Option<String> {
    let input = raw?;

    let mut seen = HashSet::new();
    let mut tokens = Vec::new();
    let mut total_len = 0usize;

    for part in input.split(',') {
        let token = sanitize_font_token(part);

        if token.is_empty() {
            continue;
        }

        let dedupe_key = token.to_ascii_lowercase();

        if !seen.insert(dedupe_key) {
            continue;
        }

        let separator_len = if tokens.is_empty() { 0 } else { 2 };

        if total_len + separator_len + token.len() > MAX_FONT_FAMILY_LENGTH {
            if tokens.is_empty() {
                let mut end = token.len().min(MAX_FONT_FAMILY_LENGTH);

                while end > 0 && !token.is_char_boundary(end) {
                    end -= 1;
                }

                let sliced = token[..end].trim();

                if !sliced.is_empty() {
                    tokens.push(sliced.to_string());
                }
            }

            break;
        }

        total_len += separator_len + token.len();

        tokens.push(token);
    }

    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::FrameRateLimit;

    #[test]
    fn frame_rate_limit_variants_roundtrip_serde() {
        assert_eq!(
            FrameRateLimit::ALL,
            [
                FrameRateLimit::Vsync,
                FrameRateLimit::Fps144,
                FrameRateLimit::Fps120,
                FrameRateLimit::Fps60,
                FrameRateLimit::Fps30,
            ]
        );

        let pairs = [
            (FrameRateLimit::Vsync, "\"vsync\""),
            (FrameRateLimit::Fps144, "\"144\""),
            (FrameRateLimit::Fps120, "\"120\""),
            (FrameRateLimit::Fps60, "\"60\""),
            (FrameRateLimit::Fps30, "\"30\""),
        ];

        for (variant, expected_json) in pairs {
            let encoded = serde_json::to_string(&variant).expect("serialize frame rate limit");

            assert_eq!(encoded, expected_json);

            let decoded: FrameRateLimit =
                serde_json::from_str(&encoded).expect("deserialize frame rate limit");

            assert_eq!(decoded, variant);
        }
    }
}
