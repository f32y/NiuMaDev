use std::str;

use gpui::{AssetSource, Fill, Rgba, Styled};
use nmd_ui::{
    IconName, MotionConfig, Theme, ThemeColorSpec, ThemeContrast, ThemeMode, ThemeSpec,
    TypographyScale, UiAssets, contrast_foreground, hex_hsla, parse_css_color, tooltip_surface,
};

#[test]
fn all_embedded_svg_assets_load_and_contain_svg_markup() {
    let assets = UiAssets;

    assert_eq!(IconName::ALL.len(), 88);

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

    let listed = assets.list("icons/").expect("list succeeds");

    assert_eq!(listed.len(), IconName::ALL.len());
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

    for mode in [ThemeMode::Light, ThemeMode::Dark] {
        let normal = Theme::from_spec(ThemeSpec {
            id: "default",
            name: "Default",
            mode,
            contrast: ThemeContrast::Default,
            colors: ThemeColorSpec::default(),
            accent_override: None,
            code_theme: None,
            motion: MotionConfig::default(),
            typography: TypographyScale::default(),
        });

        let strong = Theme::from_spec(ThemeSpec {
            id: "default",
            name: "Default",
            mode,
            contrast: ThemeContrast::Strong,
            colors: ThemeColorSpec::default(),
            accent_override: Some("#10b981"),
            code_theme: None,
            motion: MotionConfig::default(),
            typography: TypographyScale::default(),
        });

        assert_eq!(normal.id.as_ref(), "default");
        assert_eq!(normal.appearance, mode);
        assert_ne!(normal.border_subtle, strong.border_subtle);
        assert_ne!(normal.accent, strong.accent);
        assert_eq!(normal.shadow_glass.len(), 2);
        assert_eq!(normal.shadow_elevated_input.len(), 2);
        assert_eq!(normal.shadow_primary_cta.len(), 2);
        assert_eq!(normal.shadow_chip.len(), 2);
        assert_ne!(normal.surface_hairline, strong.surface_hairline);
    }
}

#[test]
fn tooltip_surface_follows_theme_popover_tokens() {
    let light = Theme::default_light();
    let dark = Theme::default_dark();

    let ocean_dark = Theme::from_spec(ThemeSpec {
        id: "ocean",
        name: "Ocean",
        mode: ThemeMode::Dark,
        contrast: ThemeContrast::Default,
        colors: ThemeColorSpec {
            bg_canvas: Some("#1f2a34"),
            fg_primary: Some("#f4f7fb"),
            border_strong: Some("#44596c"),
            ..ThemeColorSpec::default()
        },
        accent_override: None,
        code_theme: None,
        motion: MotionConfig::default(),
        typography: TypographyScale::default(),
    });

    for theme in [&light, &dark, &ocean_dark] {
        let mut surface = tooltip_surface(theme);

        let style = surface.style();

        assert_eq!(style.background, Some(Fill::from(theme.bg_popover)));
        assert_eq!(style.border_color, Some(theme.border_strong));
        assert_eq!(style.text.color, Some(theme.fg_primary));
    }

    assert_ne!(light.bg_popover, dark.bg_popover);
    assert_ne!(dark.bg_popover, ocean_dark.bg_popover);
}
