use std::path::PathBuf;

use gpui::{FontFallbacks, Hsla, Rgba, SharedString, hsla, rgb};
use nmd_protocol::id::TerminalProfileId;
use nmd_protocol::terminal::{
    TERMINAL_COLOR_SCHEME_FOLLOW_APP, TERMINAL_FONT_SIZE_DEFAULT, TERMINAL_LINE_HEIGHT_DEFAULT,
    TerminalColorScheme, TerminalPreferences, TerminalProfile, TerminalProfileIcon,
    TerminalPromptPosition,
};
use nmd_protocol::terminal_theme::builtin_terminal_color_schemes;
use nmd_protocol::theme::ThemeAppearance;
use nmd_terminal::{CursorShape, Rgb, TerminalPalette, find_terminal_profile};
use nmd_ui::{IconName, Theme, default_font_fallbacks, default_mono_font_family};

/// Pure value-type display configuration for `TerminalPane`.
#[derive(Clone, Debug, PartialEq)]
pub struct TerminalConfig {
    pub font_family: SharedString,
    pub font_fallbacks: FontFallbacks,
    pub font_size: f32,
    pub line_height: f32,
    pub prompt_position: TerminalPromptPosition,
    pub command_blocks: bool,
    pub option_as_meta: bool,
    pub cursor_shape: CursorShape,
    pub workspace_root: Option<PathBuf>,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            font_family: SharedString::new_static(default_mono_font_family()),
            font_fallbacks: default_font_fallbacks(),
            font_size: f32::from(TERMINAL_FONT_SIZE_DEFAULT),
            line_height: TERMINAL_LINE_HEIGHT_DEFAULT,
            prompt_position: TerminalPromptPosition::Bottom,
            command_blocks: true,
            option_as_meta: false,
            cursor_shape: CursorShape::Block,
            workspace_root: None,
        }
    }
}

/// Resolved terminal color palette and chrome accents with zero global state.
#[derive(Clone, Debug, PartialEq)]
pub struct TerminalTheme {
    pub background: Hsla,
    pub foreground: Hsla,
    pub cursor: Hsla,
    pub selection_bg: Hsla,
    pub search_match_bg: Hsla,
    pub search_active_bg: Hsla,
    pub block_separator: Hsla,
    pub block_success: Hsla,
    pub block_failure: Hsla,
    pub block_running: Hsla,
    pub block_input: Hsla,
    pub header_fg: Hsla,
    pub header_bg: Hsla,
    pub scrollbar_thumb: Hsla,
    pub scrollbar_thumb_hover: Hsla,
    pub link_color: Hsla,
    pub palette: TerminalPalette,
}

impl TerminalTheme {
    /// Builds a `TerminalTheme` from the active app `Theme` and an optional
    /// resolved `TerminalColorScheme` (`None` derives colors from the app theme).
    pub fn from_ui_theme(ui_theme: &Theme, scheme: Option<&TerminalColorScheme>) -> Self {
        let is_dark = scheme.map_or(ui_theme.is_dark(), |s| {
            s.appearance == ThemeAppearance::Dark
        });

        let (palette, selection_bg) = match scheme {
            Some(scheme) => {
                let palette = TerminalPalette::from_color_scheme(scheme);

                let sel_rgb = Rgb::from_hex(&scheme.selection_background)
                    .unwrap_or_else(|| hsla_to_rgb(ui_theme.accent_soft));

                (palette, rgb_to_hsla(sel_rgb, 0.45))
            }
            None => {
                let baseline_id = if is_dark {
                    "builtin:tokyo-night"
                } else {
                    "builtin:github-light"
                };

                let mut palette = builtin_terminal_color_schemes()
                    .iter()
                    .find(|item| item.id == baseline_id)
                    .map(TerminalPalette::from_color_scheme)
                    .unwrap_or_default();

                palette.background = hsla_to_rgb(ui_theme.bg_canvas);
                palette.foreground = hsla_to_rgb(ui_theme.fg_primary);
                palette.cursor = hsla_to_rgb(ui_theme.accent);

                (palette, ui_theme.accent_soft.alpha(0.45))
            }
        };

        let background = rgb_to_hsla(palette.background, 1.0);
        let foreground = rgb_to_hsla(palette.foreground, 1.0);
        let cursor = rgb_to_hsla(palette.cursor, 1.0);

        let (block_separator, block_input, scrollbar_thumb, scrollbar_thumb_hover) = if is_dark {
            (
                hsla(0.0, 0.0, 1.0, 0.08),
                rgb_to_hsla(Rgb::new(0xEB, 0xCB, 0x8B), 1.0),
                hsla(0.0, 0.0, 1.0, 0.22),
                hsla(0.0, 0.0, 1.0, 0.40),
            )
        } else {
            (
                hsla(0.0, 0.0, 0.0, 0.09),
                rgb_to_hsla(Rgb::new(0xD4, 0x9B, 0x27), 1.0),
                hsla(0.0, 0.0, 0.0, 0.22),
                hsla(0.0, 0.0, 0.0, 0.40),
            )
        };

        Self {
            background,
            foreground,
            cursor,
            selection_bg,
            search_match_bg: rgb_to_hsla(Rgb::new(0xEB, 0xCB, 0x8B), 0.30),
            search_active_bg: rgb_to_hsla(Rgb::new(0xE0, 0xAF, 0x68), 0.65),
            block_separator,
            block_success: rgb_to_hsla(Rgb::new(0xA3, 0xBE, 0x8C), 1.0),
            block_failure: rgb_to_hsla(Rgb::new(0xBF, 0x61, 0x6A), 1.0),
            block_running: rgb_to_hsla(Rgb::new(0x88, 0xC0, 0xD0), 1.0),
            block_input,
            header_fg: foreground.alpha(0.65),
            header_bg: background.alpha(0.88),
            scrollbar_thumb,
            scrollbar_thumb_hover,
            link_color: ui_theme.accent,
            palette,
        }
    }
}

impl Default for TerminalTheme {
    fn default() -> Self {
        let palette = builtin_terminal_color_schemes()
            .first()
            .map(TerminalPalette::from_color_scheme)
            .unwrap_or_default();

        Self {
            background: rgb_to_hsla(palette.background, 1.0),
            foreground: rgb_to_hsla(palette.foreground, 1.0),
            cursor: rgb_to_hsla(palette.cursor, 1.0),
            selection_bg: rgb_to_hsla(Rgb::new(0x33, 0x46, 0x7C), 0.55),
            search_match_bg: rgb_to_hsla(Rgb::new(0xEB, 0xCB, 0x8B), 0.30),
            search_active_bg: rgb_to_hsla(Rgb::new(0xE0, 0xAF, 0x68), 0.65),
            block_separator: hsla(0.0, 0.0, 1.0, 0.08),
            block_success: rgb_to_hsla(Rgb::new(0xA3, 0xBE, 0x8C), 1.0),
            block_failure: rgb_to_hsla(Rgb::new(0xBF, 0x61, 0x6A), 1.0),
            block_running: rgb_to_hsla(Rgb::new(0x88, 0xC0, 0xD0), 1.0),
            block_input: rgb_to_hsla(Rgb::new(0xEB, 0xCB, 0x8B), 1.0),
            header_fg: hsla(0.0, 0.0, 0.78, 0.72),
            header_bg: rgb_to_hsla(palette.background, 0.88),
            scrollbar_thumb: hsla(0.0, 0.0, 1.0, 0.22),
            scrollbar_thumb_hover: hsla(0.0, 0.0, 1.0, 0.40),
            link_color: rgb_to_hsla(Rgb::new(0x7A, 0xA2, 0xF7), 1.0),
            palette,
        }
    }
}

/// Host-provided labels for command block hover actions and find bar UI so
/// `nmd_terminal_ui` stays decoupled from application i18n bundles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalActionLabels {
    pub copy_command: SharedString,
    pub copy_output: SharedString,
    pub rerun: SharedString,
    pub ask_agent: SharedString,
    pub find_placeholder: SharedString,
    pub find_no_results: SharedString,
    pub match_case: SharedString,
    pub copy: SharedString,
    pub paste: SharedString,
    pub clear: SharedString,
    pub find: SharedString,
    pub select_all: SharedString,
}

impl Default for TerminalActionLabels {
    fn default() -> Self {
        Self {
            copy_command: SharedString::new_static("Copy Command"),
            copy_output: SharedString::new_static("Copy Output"),
            rerun: SharedString::new_static("Rerun"),
            ask_agent: SharedString::new_static("Ask Agent"),
            find_placeholder: SharedString::new_static("Find in terminal..."),
            find_no_results: SharedString::new_static("No results"),
            match_case: SharedString::new_static("Match Case"),
            copy: SharedString::new_static("Copy"),
            paste: SharedString::new_static("Paste"),
            clear: SharedString::new_static("Clear"),
            find: SharedString::new_static("Find"),
            select_all: SharedString::new_static("Select All"),
        }
    }
}

/// Host-provided labels for the bottom `TerminalDrawerPane` so `nmd_terminal_ui` stays
/// decoupled from application i18n bundles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalDrawerLabels {
    pub promote_to_tab: SharedString,
    pub clear: SharedString,
    pub restart: SharedString,
    pub minimize_drawer: SharedString,
    pub close_drawer: SharedString,
    pub spawning: SharedString,
}

impl Default for TerminalDrawerLabels {
    fn default() -> Self {
        Self {
            promote_to_tab: SharedString::new_static("Promote to Tab"),
            clear: SharedString::new_static("Clear"),
            restart: SharedString::new_static("Restart"),
            minimize_drawer: SharedString::new_static("Minimize"),
            close_drawer: SharedString::new_static("Close"),
            spawning: SharedString::new_static("Starting terminal..."),
        }
    }
}

/// Resolves the effective `TerminalColorScheme` for `profile_id` and active UI appearance.
/// Returns `None` when `"follow-theme"` is active so `TerminalTheme::from_ui_theme` derives
/// colors directly from the active app `Theme`.
pub fn resolve_terminal_color_scheme(
    prefs: &TerminalPreferences,
    profiles: &[TerminalProfile],
    profile_id: Option<&TerminalProfileId>,
    appearance: ThemeAppearance,
) -> Option<TerminalColorScheme> {
    let profile_scheme_id =
        find_terminal_profile(profiles, profile_id.map(TerminalProfileId::as_str))
            .and_then(|profile| profile.color_scheme_id.as_deref())
            .map(str::trim)
            .filter(|id| !id.is_empty());

    let slot_id = profile_scheme_id.unwrap_or(match appearance {
        ThemeAppearance::Light => prefs.light_scheme_id.as_str(),
        ThemeAppearance::Dark => prefs.dark_scheme_id.as_str(),
    });

    if slot_id.is_empty()
        || slot_id.eq_ignore_ascii_case(TERMINAL_COLOR_SCHEME_FOLLOW_APP)
        || slot_id.eq_ignore_ascii_case("follow-theme")
    {
        return None;
    }

    prefs
        .color_schemes
        .iter()
        .find(|scheme| scheme.id == slot_id)
        .or_else(|| {
            builtin_terminal_color_schemes()
                .iter()
                .find(|scheme| scheme.id == slot_id)
        })
        .cloned()
}

/// Builds a pure value-type `TerminalConfig` from `TerminalPreferences`, fallback monospace font,
/// and optional workspace root directory.
pub fn build_terminal_config(
    prefs: &TerminalPreferences,
    default_mono_font: &SharedString,
    workspace_root: Option<&str>,
) -> TerminalConfig {
    let font_family = prefs
        .font_family
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| SharedString::from(name.to_string()))
        .unwrap_or_else(|| default_mono_font.clone());

    TerminalConfig {
        font_family,
        font_fallbacks: default_font_fallbacks(),
        font_size: f32::from(prefs.font_size),
        line_height: prefs.line_height,
        prompt_position: prefs.prompt_position,
        command_blocks: prefs.command_blocks,
        option_as_meta: prefs.option_as_meta,
        cursor_shape: CursorShape::Block,
        workspace_root: workspace_root
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(PathBuf::from),
    }
}

/// Builds a resolved `TerminalTheme` honoring profile override -> appearance slot -> follow-theme.
pub fn build_terminal_theme(
    prefs: &TerminalPreferences,
    profiles: &[TerminalProfile],
    profile_id: Option<&TerminalProfileId>,
    ui_theme: &Theme,
) -> TerminalTheme {
    let appearance = if ui_theme.is_dark() {
        ThemeAppearance::Dark
    } else {
        ThemeAppearance::Light
    };

    let scheme = resolve_terminal_color_scheme(prefs, profiles, profile_id, appearance);

    TerminalTheme::from_ui_theme(ui_theme, scheme.as_ref())
}

/// Maps a persisted `TerminalProfileIcon` onto a bundled Lucide `IconName`.
pub fn terminal_profile_icon(icon: Option<TerminalProfileIcon>) -> IconName {
    match icon.unwrap_or(TerminalProfileIcon::Terminal) {
        TerminalProfileIcon::Terminal => IconName::Terminal,
        TerminalProfileIcon::Powershell => IconName::SquareTerminal,
        TerminalProfileIcon::Cmd => IconName::Monitor,
        TerminalProfileIcon::Bash => IconName::Code2,
        TerminalProfileIcon::Zsh => IconName::Command,
        TerminalProfileIcon::Fish => IconName::Sparkles,
        TerminalProfileIcon::Wsl => IconName::Box,
        TerminalProfileIcon::Ssh => IconName::Globe,
        TerminalProfileIcon::Custom => IconName::Wrench,
    }
}

pub(crate) fn rgb_to_u32(color: Rgb) -> u32 {
    (u32::from(color.r) << 16) | (u32::from(color.g) << 8) | u32::from(color.b)
}

pub(crate) fn rgb_to_hsla(color: Rgb, alpha: f32) -> Hsla {
    let base: Hsla = rgb(rgb_to_u32(color)).into();

    base.alpha(alpha)
}

pub(crate) fn hsla_to_rgb(color: Hsla) -> Rgb {
    let rgba: Rgba = color.into();

    Rgb::new(
        (rgba.r.clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgba.g.clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgba.b.clamp(0.0, 1.0) * 255.0).round() as u8,
    )
}
