use std::str;

use gpui::{AssetSource, Rgba};
use nmd_ui::{IconName, UiAssets, parse_css_color};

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
