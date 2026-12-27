//! Embedded AI provider logos (`AssetSource` + `ProviderIcon` widget) generated at compile
//! time from `assets/icons/providers/*.svg` and resolved through `nmd_protocol::brand_catalog`.

use std::borrow::Cow;

use gpui::{
    App, AssetSource, Hsla, IntoElement, ParentElement, Pixels, RenderOnce, Result, SharedString,
    Styled, Window, div, px, svg,
};
use nmd_protocol::brand_catalog;

use crate::styled_ext::center_box;
use crate::{ActiveTheme, IconName, parse_css_color};

include!(concat!(env!("OUT_DIR"), "/provider_icons_gen.rs"));

/// Static identifier for a bundled AI provider SVG icon generated from `assets/icons/providers/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProviderLogo(&'static str);

impl ProviderLogo {
    pub const ALL: &'static [Self] = ALL_PROVIDER_LOGOS;

    pub const fn icon_key(self) -> &'static str {
        self.0
    }

    pub fn display_name(self) -> &'static str {
        brand_catalog::resolve_brand_exact(self.0).map_or(self.0, |entry| entry.display_name)
    }

    pub fn path(self) -> &'static str {
        GENERATED_PROVIDER_ICONS
            .iter()
            .find(|entry| entry.key == self.0)
            .map_or(IconName::Bot.path(), |entry| entry.path)
    }

    pub fn bytes(self) -> &'static [u8] {
        GENERATED_PROVIDER_ICONS
            .iter()
            .find(|entry| entry.key == self.0)
            .map_or(&[], |entry| entry.bytes)
    }

    /// Returns this logo's SVG asset path, or the generic bot icon path when `None`.
    pub fn asset_path_or_fallback(logo: Option<Self>) -> &'static str {
        match logo {
            Some(logo) => logo.path(),
            None => IconName::Bot.path(),
        }
    }

    /// Resolves a [`ProviderLogo`] from a canonical icon key or alias (case-insensitive,
    /// ignoring `-`, `_`, and whitespace separators).
    pub fn from_icon_key(key: &str) -> Option<Self> {
        let candidate = brand_catalog::resolve_icon_key_exact(key);

        if let Some(canonical) = candidate
            && let Some(entry) = GENERATED_PROVIDER_ICONS
                .iter()
                .find(|entry| entry.key == canonical)
        {
            return Some(Self(entry.key));
        }

        let normalized: String = key
            .chars()
            .filter(|ch| !matches!(ch, '-' | '_') && !ch.is_whitespace())
            .map(|ch| ch.to_ascii_lowercase())
            .collect();

        GENERATED_PROVIDER_ICONS
            .iter()
            .find(|entry| entry.key == normalized)
            .map(|entry| Self(entry.key))
    }
}

/// Embedded AI provider SVG asset source composed with `nmd_ui::UiAssets` at app startup.
pub struct ProviderAssets;

impl AssetSource for ProviderAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        for entry in GENERATED_PROVIDER_ICONS {
            if entry.path == path {
                return Ok(Some(Cow::Borrowed(entry.bytes)));
            }
        }

        Ok(None)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut results = Vec::new();

        for entry in GENERATED_PROVIDER_ICONS {
            if entry.path.starts_with(path) {
                results.push(SharedString::from(entry.path));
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

    pub fn from_key(icon_key: &str) -> Self {
        Self::new(ProviderLogo::from_icon_key(icon_key))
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

        center_box()
            .relative()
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
        assert!(!ProviderLogo::ALL.is_empty());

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

        for (raw, expected) in [
            ("antigravity", "antigravity"),
            ("agy", "antigravity"),
            ("claude-code", "claudecode"),
            ("claude", "claudecode"),
            ("codex", "codex"),
            ("deepseek", "deepseek"),
            ("dsh", "deepseek"),
            ("gemini-cli", "geminicli"),
            ("GitHub Copilot", "githubcopilot"),
            ("opencode", "opencode"),
        ] {
            let resolved = ProviderLogo::from_icon_key(raw)
                .unwrap_or_else(|| panic!("expected logo for {raw}"));
            assert_eq!(resolved.icon_key(), expected);
        }

        assert_eq!(ProviderLogo::from_icon_key("unknown-agent"), None);
    }
}
