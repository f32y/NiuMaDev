use std::str;

use gpui::{AssetSource, Rgba};
use nmd_protocol::provider::ProviderKind;
use nmd_protocol::theme::{DiffPalettePreference, ThemeAppearance};
use nmd_ui::assets::{APP_ICON_ASSET_PATH, IconName, ProviderLogo, UiAssets};
use nmd_ui::theme::{Theme, ThemeContrast, contrast_foreground, hex_hsla, parse_css_color};

#[test]
fn all_embedded_svg_assets_load_and_contain_svg_markup() {
    let assets = UiAssets;

    assert_eq!(IconName::ALL.len(), 74);
    assert_eq!(ProviderLogo::ALL.len(), 14);

    for icon in IconName::ALL {
        let loaded = assets
            .load(icon.path())
            .expect("asset load succeeds")
            .expect("lucide icon exists");

        let markup = str::from_utf8(&loaded).expect("utf8 svg");

        assert!(
            markup.starts_with("<svg"),
            "unexpected svg for {}",
            icon.path()
        );
    }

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

    assert_eq!(listed.len(), IconName::ALL.len() + ProviderLogo::ALL.len());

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

#[test]
fn css_color_parser_supports_hex_rgb_hsl_and_oklch() {
    let hex3 = Rgba::from(parse_css_color("#f0a").expect("hex3"));

    assert!((hex3.r - 1.0).abs() < 0.01);
    assert!(hex3.g.abs() < 0.01);
    assert!((hex3.b - 0.667).abs() < 0.02);

    let hex6 = Rgba::from(parse_css_color("#2f75c3").expect("hex6"));

    assert!((hex6.r - 47.0 / 255.0).abs() < 0.01);
    assert!((hex6.g - 117.0 / 255.0).abs() < 0.01);
    assert!((hex6.b - 195.0 / 255.0).abs() < 0.01);

    let hex8 = Rgba::from(parse_css_color("#2f75c380").expect("hex8"));

    assert!((hex8.a - 128.0 / 255.0).abs() < 0.02);

    let rgb = Rgba::from(parse_css_color("rgba(47, 117, 195, 50%)").expect("rgba"));

    assert!((rgb.r - 47.0 / 255.0).abs() < 0.01);
    assert!((rgb.a - 0.5).abs() < 0.01);

    let hsl = Rgba::from(parse_css_color("hsl(210deg 60% 50%)").expect("hsl"));

    assert!(hsl.b > hsl.r);

    let oklch = Rgba::from(parse_css_color("oklch(0.62 0.14 250)").expect("oklch"));

    assert!(oklch.b > oklch.r);
    assert!(parse_css_color("not-a-color").is_none());
}

#[test]
fn contrast_and_builtin_theme_resolution_work_for_light_and_dark() {
    let light_fg = Rgba::from(contrast_foreground(hex_hsla(0xffffff)));
    let dark_fg = Rgba::from(contrast_foreground(hex_hsla(0x2f75c3)));

    assert!(light_fg.r < 0.1);
    assert!(dark_fg.r > 0.9);

    for theme_id in ["default", "ocean", "grove"] {
        for appearance in [ThemeAppearance::Light, ThemeAppearance::Dark] {
            let normal = Theme::resolve_builtin(
                theme_id,
                appearance,
                ThemeContrast::Default,
                None,
                DiffPalettePreference::FollowTheme,
            );

            let strong = Theme::resolve_builtin(
                theme_id,
                appearance,
                ThemeContrast::Strong,
                Some("#10b981"),
                DiffPalettePreference::HighContrast,
            );

            assert_eq!(normal.id.as_str(), theme_id);
            assert_eq!(normal.appearance, appearance);
            assert_ne!(normal.border_subtle, strong.border_subtle);
            assert_ne!(normal.accent, strong.accent);
            assert_eq!(normal.shadow_glass.len(), 2);
            assert_eq!(normal.shadow_composer_card.len(), 2);
            assert_eq!(normal.shadow_composer_card_focus.len(), 2);
            assert_eq!(normal.shadow_send_button.len(), 2);
            assert_eq!(normal.shadow_chip.len(), 2);
            assert_ne!(normal.surface_hairline, strong.surface_hairline);
        }
    }
}
