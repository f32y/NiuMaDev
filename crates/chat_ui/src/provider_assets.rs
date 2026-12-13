//! Embedded AI provider logos (`AssetSource` + `ProviderIcon` widget).

use std::borrow::Cow;

use gpui::{
    App, AssetSource, Hsla, IntoElement, ParentElement, Pixels, RenderOnce, Result, SharedString,
    Styled, Window, div, px, svg,
};
use nmd_ui::{ActiveTheme, IconName, parse_css_color};

macro_rules! define_provider_logos {
    ($( $variant:ident => $file:literal ),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum ProviderLogo {
            $( $variant, )+
        }

        impl ProviderLogo {
            pub const ALL: &'static [Self] = &[ $( Self::$variant, )+ ];

            pub const fn icon_key(self) -> &'static str {
                match self {
                    $( Self::$variant => $file, )+
                }
            }

            pub const fn path(self) -> &'static str {
                match self {
                    $( Self::$variant => concat!("icons/providers/", $file, ".svg"), )+
                }
            }

            pub const fn bytes(self) -> &'static [u8] {
                match self {
                    $( Self::$variant => include_bytes!(concat!("../../../assets/icons/providers/", $file, ".svg")), )+
                }
            }
        }
    };
}

define_provider_logos!(
    Amp => "amp",
    Antigravity => "antigravity",
    ClaudeCode => "claudecode",
    Cline => "cline",
    Codex => "codex",
    Cursor => "cursor",
    DeepSeek => "deepseek",
    GeminiCli => "geminicli",
    GitHubCopilot => "githubcopilot",
    Goose => "goose",
    Kiro => "kiro",
    OpenCode => "opencode",
    RooCode => "roocode",
    Windsurf => "windsurf",
);

impl ProviderLogo {
    /// Returns this logo's SVG asset path, or the generic bot icon path when `None`.
    pub const fn asset_path_or_fallback(logo: Option<Self>) -> &'static str {
        match logo {
            Some(logo) => logo.path(),
            None => IconName::Bot.path(),
        }
    }

    /// Resolves a [`ProviderLogo`] from a canonical icon key (case-insensitive, ignoring `-`, `_`,
    /// and whitespace separators).
    pub fn from_icon_key(key: &str) -> Option<Self> {
        let normalized: String = key
            .chars()
            .filter(|ch| !matches!(ch, '-' | '_') && !ch.is_whitespace())
            .map(|ch| ch.to_ascii_lowercase())
            .collect();

        match normalized.as_str() {
            "amp" => Some(Self::Amp),
            "antigravity" | "agy" => Some(Self::Antigravity),
            "claudecode" | "claude" => Some(Self::ClaudeCode),
            "cline" => Some(Self::Cline),
            "codex" => Some(Self::Codex),
            "cursor" => Some(Self::Cursor),
            "deepseek" | "dsh" => Some(Self::DeepSeek),
            "geminicli" | "gemini" => Some(Self::GeminiCli),
            "githubcopilot" | "copilot" => Some(Self::GitHubCopilot),
            "goose" => Some(Self::Goose),
            "kiro" => Some(Self::Kiro),
            "opencode" => Some(Self::OpenCode),
            "roocode" | "roo" => Some(Self::RooCode),
            "windsurf" => Some(Self::Windsurf),
            _ => None,
        }
    }
}

/// Embedded AI provider SVG asset source composed with `nmd_ui::UiAssets` at app startup.
pub struct ProviderAssets;

impl AssetSource for ProviderAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        for logo in ProviderLogo::ALL {
            if logo.path() == path {
                return Ok(Some(Cow::Borrowed(logo.bytes())));
            }
        }

        Ok(None)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut results = Vec::new();

        for logo in ProviderLogo::ALL {
            if logo.path().starts_with(path) {
                results.push(SharedString::from(logo.path()));
            }
        }

        Ok(results)
    }
}

/// Monochrome AI provider logo with an optional corner accent indicator dot.
#[derive(IntoElement)]
pub struct ProviderIcon {
    logo: Option<ProviderLogo>,
    size: Pixels,
    color: Option<Hsla>,
    accent_dot: Option<Hsla>,
}

impl ProviderIcon {
    pub fn new(logo: Option<ProviderLogo>) -> Self {
        Self {
            logo,
            size: px(16.0),
            color: None,
            accent_dot: None,
        }
    }

    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;

        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);

        self
    }

    pub fn accent_css(mut self, css_color: Option<&str>) -> Self {
        self.accent_dot = css_color.and_then(parse_css_color);

        self
    }
}

impl RenderOnce for ProviderIcon {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let color = self.color.unwrap_or(theme.fg_primary);
        let path = ProviderLogo::asset_path_or_fallback(self.logo);

        let glyph = svg()
            .path(path)
            .size(self.size)
            .flex_shrink_0()
            .text_color(color);

        let Some(dot_color) = self.accent_dot else {
            return glyph.into_any_element();
        };

        div()
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(glyph)
            .child(
                div()
                    .absolute()
                    .right(px(-2.0))
                    .bottom(px(-2.0))
                    .size(px(8.0))
                    .rounded_full()
                    .bg(dot_color)
                    .border(px(1.5))
                    .border_color(theme.bg_panel),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::str;

    use super::*;

    #[test]
    fn provider_and_brand_assets_load_cleanly() {
        let assets = ProviderAssets;

        assert_eq!(ProviderLogo::ALL.len(), 14);

        for logo in ProviderLogo::ALL {
            let loaded = assets
                .load(logo.path())
                .expect("asset load succeeds")
                .expect("provider logo exists");

            let markup = str::from_utf8(&loaded).expect("utf8 svg");

            assert!(
                markup.contains("<svg"),
                "unexpected svg for {}",
                logo.path()
            );
        }

        let listed = assets.list("icons/").expect("list succeeds");

        assert_eq!(listed.len(), ProviderLogo::ALL.len());
    }

    #[test]
    fn provider_logo_resolves_canonical_icon_keys() {
        for logo in ProviderLogo::ALL {
            assert_eq!(ProviderLogo::from_icon_key(logo.icon_key()), Some(*logo));
        }

        assert_eq!(
            ProviderLogo::from_icon_key("antigravity"),
            Some(ProviderLogo::Antigravity)
        );
        assert_eq!(
            ProviderLogo::from_icon_key("claude-code"),
            Some(ProviderLogo::ClaudeCode)
        );
        assert_eq!(
            ProviderLogo::from_icon_key("codex"),
            Some(ProviderLogo::Codex)
        );
        assert_eq!(
            ProviderLogo::from_icon_key("deepseek"),
            Some(ProviderLogo::DeepSeek)
        );
        assert_eq!(
            ProviderLogo::from_icon_key("gemini-cli"),
            Some(ProviderLogo::GeminiCli)
        );
        assert_eq!(
            ProviderLogo::from_icon_key("GitHub Copilot"),
            Some(ProviderLogo::GitHubCopilot)
        );
        assert_eq!(
            ProviderLogo::from_icon_key("opencode"),
            Some(ProviderLogo::OpenCode)
        );
        assert_eq!(ProviderLogo::from_icon_key("unknown-agent"), None);
    }
}
