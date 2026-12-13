//! Theme resolution, font antialiasing mapping, UI label sync, and OS locale detection.

use std::env;

use gpui::{App, TextRenderingMode};
use nmd_i18n::tr;
use nmd_protocol::state::{FontAntialiasing, ResolvedLocale, ThemeContrastPreference};
use nmd_protocol::theme::{CustomThemeFile, DiffPalettePreference, ThemeAppearance};
use nmd_ui::{
    DiffPalette, MotionConfig, Theme, ThemeColorSpec, ThemeContrast, ThemeDiffSpec, ThemeMode,
    ThemeSpec, TypographyScale, UiLabels, parse_css_color,
};

pub fn sync_ui_labels(cx: &mut App) {
    UiLabels::set(
        cx,
        UiLabels {
            menu_cut: tr!(cx, "menu.cut"),
            menu_copy: tr!(cx, "menu.copy"),
            menu_paste: tr!(cx, "menu.paste"),
            menu_select_all: tr!(cx, "menu.select_all"),
            font_search_placeholder: tr!(cx, "settings.font_search_placeholder"),
            font_system_default: tr!(cx, "settings.font_system_default"),
            font_default_with_name: tr!(cx, "settings.font_default_with_name"),
            font_refresh: tr!(cx, "settings.font_refresh"),
            font_no_results: tr!(cx, "settings.font_no_results"),
            font_loading: tr!(cx, "settings.font_loading"),
            font_not_installed: tr!(cx, "settings.font_not_installed"),
            font_group_recommended: tr!(cx, "settings.font_group_recommended"),
            font_group_all: tr!(cx, "settings.font_group_all"),
        },
    );
}

pub fn text_rendering_mode_for_antialiasing(mode: FontAntialiasing) -> TextRenderingMode {
    match mode {
        FontAntialiasing::Subpixel => TextRenderingMode::Subpixel,
        FontAntialiasing::Grayscale => TextRenderingMode::Grayscale,
        FontAntialiasing::Off => TextRenderingMode::Aliased,
    }
}

pub(super) fn resolve_theme_from_file(
    file: &CustomThemeFile,
    appearance: ThemeAppearance,
    contrast: ThemeContrast,
    accent_override: Option<&str>,
    diff_palette: DiffPalettePreference,
    motion: MotionConfig,
    typography: TypographyScale,
) -> Theme {
    let variant = match appearance {
        ThemeAppearance::Light => file
            .variants
            .light
            .as_ref()
            .or(file.variants.dark.as_ref())
            .expect("theme has at least one variant"),
        ThemeAppearance::Dark => file
            .variants
            .dark
            .as_ref()
            .or(file.variants.light.as_ref())
            .expect("theme has at least one variant"),
    };

    let colors = &variant.colors;

    let bg_frame = if parse_css_color(&colors.bg_sidebar).is_some() {
        Some(colors.bg_sidebar.as_str())
    } else {
        Some(colors.bg_app.as_str())
    };

    let mode = match appearance {
        ThemeAppearance::Light => ThemeMode::Light,
        ThemeAppearance::Dark => ThemeMode::Dark,
    };

    let mapped_diff_palette = match diff_palette {
        DiffPalettePreference::FollowTheme => DiffPalette::FollowTheme,
        DiffPalettePreference::GithubClassic => DiffPalette::GithubClassic,
        DiffPalettePreference::HighContrast => DiffPalette::HighContrast,
        DiffPalettePreference::ColorblindSafe => DiffPalette::ColorblindSafe,
    };

    let diff = variant.diff.as_ref().map(|d| ThemeDiffSpec {
        add_bg: d.add_bg.as_deref(),
        add_gutter: d.add_gutter.as_deref(),
        add_fg: d.add_fg.as_deref(),
        del_bg: d.del_bg.as_deref(),
        del_gutter: d.del_gutter.as_deref(),
        del_fg: d.del_fg.as_deref(),
    });

    Theme::from_spec(ThemeSpec {
        id: file.id.as_str(),
        name: file.name.as_str(),
        mode,
        contrast,
        colors: ThemeColorSpec {
            bg_frame,
            bg_canvas: Some(colors.bg_panel.as_str()),
            bg_control: colors.bg_elevated.as_deref(),
            bg_code: variant.code.as_ref().and_then(|c| c.bg.as_deref()),
            fg_primary: Some(colors.fg_primary.as_str()),
            fg_muted: colors.fg_muted.as_deref(),
            border_subtle: colors.border_subtle.as_deref(),
            border_strong: colors.border_strong.as_deref(),
            accent: Some(colors.accent.as_str()),
            accent_fg: colors.accent_fg.as_deref(),
            accent_soft: colors.accent_soft.as_deref(),
            ok: colors.ok.as_deref(),
            warn: colors.warn.as_deref(),
            danger: colors.danger.as_deref(),
        },
        accent_override,
        diff,
        diff_palette: mapped_diff_palette,
        code_theme: variant.code.as_ref().and_then(|c| c.shiki_theme.as_deref()),
        motion,
        typography,
    })
}

pub(super) fn contrast_from_preference(pref: ThemeContrastPreference) -> ThemeContrast {
    match pref {
        ThemeContrastPreference::Default => ThemeContrast::Default,
        ThemeContrastPreference::Strong => ThemeContrast::Strong,
    }
}

pub(super) fn contrast_to_preference(contrast: ThemeContrast) -> ThemeContrastPreference {
    match contrast {
        ThemeContrast::Default => ThemeContrastPreference::Default,
        ThemeContrast::Strong => ThemeContrastPreference::Strong,
    }
}

/// Parses a POSIX or BCP-47 locale tag into a supported UI locale.
pub fn parse_locale_tag(raw: &str) -> ResolvedLocale {
    let trimmed = raw.trim().trim_matches(|ch| matches!(ch, '"' | '\'' | ','));

    let base = trimmed
        .split(['.', '@'])
        .next()
        .unwrap_or("")
        .replace('_', "-")
        .to_ascii_lowercase();

    if base == "zh" || base.starts_with("zh-") {
        ResolvedLocale::ZhCn
    } else {
        ResolvedLocale::En
    }
}

/// Queries the host operating system's preferred user UI locale.
pub fn detect_os_system_locale() -> ResolvedLocale {
    if let Some(tag) = detect_platform_locale_tag() {
        return parse_locale_tag(&tag);
    }

    if let Some(tag) = detect_env_locale_tag() {
        return parse_locale_tag(&tag);
    }

    ResolvedLocale::En
}

pub(super) fn initial_system_locale() -> ResolvedLocale {
    // Keep unit tests deterministic regardless of host OS language while
    // probing the live OS locale in desktop builds.
    #[cfg(test)]
    {
        ResolvedLocale::En
    }

    #[cfg(not(test))]
    {
        detect_os_system_locale()
    }
}

fn detect_env_locale_tag() -> Option<String> {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = env::var(key) {
            let trimmed = value.trim();

            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("c") && trimmed != "POSIX" {
                return Some(trimmed.to_string());
            }
        }
    }

    None
}

#[cfg(target_os = "windows")]
fn detect_platform_locale_tag() -> Option<String> {
    // kernel32::GetUserDefaultLocaleName returns a NUL-terminated BCP-47 tag (up to 85 UTF-16 units).
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserDefaultLocaleName(lp_locale_name: *mut u16, cch_locale_name: i32) -> i32;
    }

    let mut buffer = [0u16; 85];

    // SAFETY: `buffer` is valid writable storage for `buffer.len()` UTF-16 code units.
    let written = unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), buffer.len() as i32) };

    if written <= 1 {
        return None;
    }

    let len = (written as usize).saturating_sub(1).min(buffer.len());

    Some(String::from_utf16_lossy(&buffer[..len]))
}

#[cfg(target_os = "macos")]
fn detect_platform_locale_tag() -> Option<String> {
    use std::ffi::{CStr, c_char, c_void};

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFLocaleCopyPreferredLanguages() -> *const c_void;
        fn CFArrayGetCount(the_array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(the_array: *const c_void, idx: isize) -> *const c_void;
        fn CFStringGetCString(
            the_string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> bool;
        fn CFRelease(cf: *const c_void);
    }

    // SAFETY: `CFLocaleCopyPreferredLanguages` returns a newly retained CFArray of CFString
    // elements (or NULL), released unconditionally via `CFRelease` before returning.
    unsafe {
        let langs = CFLocaleCopyPreferredLanguages();

        if langs.is_null() {
            return None;
        }

        let result = if CFArrayGetCount(langs) > 0 {
            let first = CFArrayGetValueAtIndex(langs, 0);

            if first.is_null() {
                None
            } else {
                let mut buffer = [0 as c_char; 128];

                if CFStringGetCString(
                    first,
                    buffer.as_mut_ptr(),
                    buffer.len() as isize,
                    K_CF_STRING_ENCODING_UTF8,
                ) {
                    CStr::from_ptr(buffer.as_ptr())
                        .to_str()
                        .ok()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                } else {
                    None
                }
            }
        } else {
            None
        };

        CFRelease(langs);

        result
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn detect_platform_locale_tag() -> Option<String> {
    None
}
