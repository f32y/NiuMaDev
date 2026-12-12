//! Embedded application brand icon and AI provider logos (`AssetSource` + `ProviderIcon` widget).

use std::borrow::Cow;

use gpui::{
    App, AssetSource, Hsla, IntoElement, ParentElement, Pixels, RenderOnce, Result, SharedString,
    Styled, Window, div, px, svg,
};
use nmd_protocol::provider::ProviderKind;
use nmd_ui::{ActiveTheme, IconName, parse_css_color};

/// Embedded brand application icon rendered in the About & Onboarding panels.
pub const APP_ICON_ASSET_PATH: &str = "brand/app-icon.png";

const APP_ICON_ASSET_BYTES: &[u8] = include_bytes!("../../../assets/brand/app-icon.png");

macro_rules! define_provider_logos {
    ($( $variant:ident => $file:literal ),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum ProviderLogo {
            $( $variant, )+
        }

        impl ProviderLogo {
            pub const ALL: &'static [Self] = &[ $( Self::$variant, )+ ];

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

    pub fn resolve(kind: Option<ProviderKind>, hint: Option<&str>) -> Option<Self> {
        if let Some(kind) = kind {
            match kind {
                ProviderKind::Antigravity => return Some(Self::Antigravity),
                ProviderKind::Claude => return Some(Self::ClaudeCode),
                ProviderKind::Codex => return Some(Self::Codex),
                ProviderKind::Dsh => return Some(Self::DeepSeek),
                ProviderKind::Acp => {}
            }
        }

        let lower = hint?.trim().to_ascii_lowercase();

        if lower.contains("antigravity") || lower == "agy" {
            Some(Self::Antigravity)
        } else if lower.contains("claude") {
            Some(Self::ClaudeCode)
        } else if lower.contains("codex") || lower.contains("openai") {
            Some(Self::Codex)
        } else if lower.contains("deepseek") || lower == "dsh" {
            Some(Self::DeepSeek)
        } else if lower.contains("gemini") {
            Some(Self::GeminiCli)
        } else if lower.contains("opencode") {
            Some(Self::OpenCode)
        } else if lower.contains("cursor") {
            Some(Self::Cursor)
        } else if lower.contains("copilot") {
            Some(Self::GitHubCopilot)
        } else if lower.contains("kiro") {
            Some(Self::Kiro)
        } else if lower.contains("goose") {
            Some(Self::Goose)
        } else if lower == "amp" || lower.contains("amp-") {
            Some(Self::Amp)
        } else if lower.contains("cline") {
            Some(Self::Cline)
        } else if lower.contains("roo") {
            Some(Self::RooCode)
        } else if lower.contains("windsurf") {
            Some(Self::Windsurf)
        } else {
            None
        }
    }
}

/// Embedded brand & AI provider SVG/PNG asset source composed with `nmd_ui::UiAssets` at app startup.
pub struct ProviderAssets;

impl AssetSource for ProviderAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == APP_ICON_ASSET_PATH {
            return Ok(Some(Cow::Borrowed(APP_ICON_ASSET_BYTES)));
        }

        for logo in ProviderLogo::ALL {
            if logo.path() == path {
                return Ok(Some(Cow::Borrowed(logo.bytes())));
            }
        }

        Ok(None)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut results = Vec::new();

        if APP_ICON_ASSET_PATH.starts_with(path) {
            results.push(SharedString::from(APP_ICON_ASSET_PATH));
        }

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

    pub fn accent_dot(mut self, color: Option<Hsla>) -> Self {
        self.accent_dot = color;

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

        let app_icon = assets
            .load(APP_ICON_ASSET_PATH)
            .expect("app icon load succeeds")
            .expect("app icon exists");

        assert!(app_icon.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn provider_logo_resolves_kinds_and_acp_presets() {
        assert_eq!(
            ProviderLogo::resolve(Some(ProviderKind::Antigravity), None),
            Some(ProviderLogo::Antigravity)
        );
        assert_eq!(
            ProviderLogo::resolve(Some(ProviderKind::Claude), None),
            Some(ProviderLogo::ClaudeCode)
        );
        assert_eq!(
            ProviderLogo::resolve(Some(ProviderKind::Codex), None),
            Some(ProviderLogo::Codex)
        );
        assert_eq!(
            ProviderLogo::resolve(Some(ProviderKind::Dsh), None),
            Some(ProviderLogo::DeepSeek)
        );
        assert_eq!(
            ProviderLogo::resolve(Some(ProviderKind::Acp), Some("gemini-cli")),
            Some(ProviderLogo::GeminiCli)
        );
        assert_eq!(
            ProviderLogo::resolve(Some(ProviderKind::Acp), Some("GitHub Copilot")),
            Some(ProviderLogo::GitHubCopilot)
        );
        assert_eq!(
            ProviderLogo::resolve(Some(ProviderKind::Acp), Some("opencode")),
            Some(ProviderLogo::OpenCode)
        );
        assert_eq!(
            ProviderLogo::resolve(Some(ProviderKind::Acp), Some("unknown-agent")),
            None
        );
    }
}
