use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use nmd_protocol::terminal::{
    TERMINAL_COLOR_SCHEME_FOLLOW_APP, TERMINAL_SCHEME_NAME_MAX_LEN, TerminalColorScheme,
    TerminalColorSchemeSource, detect_terminal_scheme_appearance, normalize_hex_color,
};
use nmd_protocol::theme::ThemeAppearance;
use serde_json::{Map, Value, json};
use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalColorSchemeImportFormat {
    WindowsTerminal,
    Ghostty,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalColorSchemeImport {
    pub format: TerminalColorSchemeImportFormat,
    pub schemes: Vec<TerminalColorScheme>,
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum TerminalColorSchemeImportError {
    #[error("Theme content is empty.")]
    EmptyInput,
    #[error("Invalid JSON: {0}")]
    InvalidJson(String),
    #[error(
        "JSON does not contain a valid terminal color scheme (requires background and foreground hex colors)."
    )]
    NoValidJsonSchemes,
    #[error(
        "Unrecognized terminal theme format. Expected Windows Terminal JSON or Ghostty theme lines."
    )]
    UnrecognizedFormat,
}

pub struct ResolveTerminalColorSchemeParams<'a> {
    pub app_appearance: ThemeAppearance,
    pub light_scheme_id: &'a str,
    pub dark_scheme_id: &'a str,
    pub profile_scheme_id: Option<&'a str>,
    pub custom_schemes: &'a [TerminalColorScheme],
}

static BUILTIN_SCHEMES: OnceLock<Vec<TerminalColorScheme>> = OnceLock::new();
static BUILTIN_SCHEME_IDS: OnceLock<HashSet<&'static str>> = OnceLock::new();

pub fn builtin_terminal_color_schemes() -> &'static [TerminalColorScheme] {
    BUILTIN_SCHEMES
        .get_or_init(build_builtin_schemes)
        .as_slice()
}

fn builtin_scheme_ids() -> &'static HashSet<&'static str> {
    BUILTIN_SCHEME_IDS.get_or_init(|| {
        builtin_terminal_color_schemes()
            .iter()
            .map(|scheme| scheme.id.as_str())
            .collect()
    })
}

/// Borrows all unique terminal color schemes in display order (built-ins first, then custom
/// schemes whose IDs do not collide with built-ins or earlier custom entries) without cloning.
pub fn collect_unique_terminal_color_schemes<'a>(
    custom_schemes: &'a [TerminalColorScheme],
) -> Vec<&'a TerminalColorScheme> {
    let builtins = builtin_terminal_color_schemes();

    if custom_schemes.is_empty() {
        return builtins.iter().collect();
    }

    let builtin_ids = builtin_scheme_ids();

    let mut result = Vec::with_capacity(builtins.len() + custom_schemes.len());

    result.extend(builtins.iter());

    let mut seen_custom: HashSet<&'a str> = HashSet::with_capacity(custom_schemes.len());

    for scheme in custom_schemes {
        let id = scheme.id.as_str();

        if !builtin_ids.contains(id) && seen_custom.insert(id) {
            result.push(scheme);
        }
    }

    result
}

pub fn list_all_terminal_color_schemes(
    custom_schemes: &[TerminalColorScheme],
) -> Vec<TerminalColorScheme> {
    let builtins_len = builtin_terminal_color_schemes().len();

    collect_unique_terminal_color_schemes(custom_schemes)
        .into_iter()
        .enumerate()
        .map(|(idx, scheme)| {
            let mut cloned = scheme.clone();

            if idx >= builtins_len {
                cloned.source = TerminalColorSchemeSource::Custom;
            }

            cloned
        })
        .collect()
}

fn is_follow_app_scheme_id(id: &str) -> bool {
    id.is_empty()
        || id.eq_ignore_ascii_case(TERMINAL_COLOR_SCHEME_FOLLOW_APP)
        || id.eq_ignore_ascii_case("follow-theme")
}

pub fn find_terminal_color_scheme_by_id(
    scheme_id: Option<&str>,
    custom_schemes: &[TerminalColorScheme],
) -> Option<TerminalColorScheme> {
    let id = scheme_id?.trim();

    if is_follow_app_scheme_id(id) {
        return None;
    }

    if let Some(custom) = custom_schemes.iter().find(|scheme| scheme.id == id) {
        return Some(custom.clone());
    }

    builtin_terminal_color_schemes()
        .iter()
        .find(|scheme| scheme.id == id)
        .cloned()
}

/// Resolves the effective terminal color scheme in priority order:
/// profile override -> active appearance slot (light/dark) -> follow app theme (`None`).
pub fn resolve_effective_terminal_color_scheme(
    params: &ResolveTerminalColorSchemeParams<'_>,
) -> Option<TerminalColorScheme> {
    if let Some(profile_id) = params.profile_scheme_id.map(str::trim) {
        if is_follow_app_scheme_id(profile_id) {
            return None;
        }

        if let Some(profile_match) =
            find_terminal_color_scheme_by_id(Some(profile_id), params.custom_schemes)
        {
            return Some(profile_match);
        }
    }

    let global_id = match params.app_appearance {
        ThemeAppearance::Dark => params.dark_scheme_id.trim(),
        ThemeAppearance::Light => params.light_scheme_id.trim(),
    };

    if is_follow_app_scheme_id(global_id) {
        return None;
    }

    find_terminal_color_scheme_by_id(Some(global_id), params.custom_schemes)
}

pub fn create_custom_terminal_color_scheme(
    base: &TerminalColorScheme,
    id: impl Into<String>,
    name: &str,
) -> TerminalColorScheme {
    let trimmed = name.trim();

    let resolved_name = if trimmed.is_empty() {
        "Custom Scheme".to_string()
    } else {
        truncate_scheme_name(trimmed)
    };

    let mut scheme = base.clone();

    scheme.id = id.into();
    scheme.name = resolved_name;
    scheme.source = TerminalColorSchemeSource::Custom;

    scheme
}

pub fn export_terminal_color_scheme_to_json(scheme: &TerminalColorScheme) -> String {
    let payload = json!({
        "name": scheme.name,
        "background": scheme.background,
        "foreground": scheme.foreground,
        "cursorColor": scheme.cursor_color,
        "selectionBackground": scheme.selection_background,
        "black": scheme.black,
        "red": scheme.red,
        "green": scheme.green,
        "yellow": scheme.yellow,
        "blue": scheme.blue,
        "purple": scheme.purple,
        "cyan": scheme.cyan,
        "white": scheme.white,
        "brightBlack": scheme.bright_black,
        "brightRed": scheme.bright_red,
        "brightGreen": scheme.bright_green,
        "brightYellow": scheme.bright_yellow,
        "brightBlue": scheme.bright_blue,
        "brightPurple": scheme.bright_purple,
        "brightCyan": scheme.bright_cyan,
        "brightWhite": scheme.bright_white,
    });

    match serde_json::to_string_pretty(&payload) {
        Ok(formatted) => format!("{formatted}\n"),
        Err(_) => "{}\n".to_string(),
    }
}

/// Parses imported terminal color schemes in either Windows Terminal JSON
/// (single object, array, or `{ "schemes": [...] }`) or Ghostty `key = value` syntax.
pub fn parse_terminal_color_scheme_import(
    raw_input: &str,
    fallback_name: Option<&str>,
    mut generate_id: impl FnMut() -> String,
) -> Result<TerminalColorSchemeImport, TerminalColorSchemeImportError> {
    parse_terminal_color_scheme_import_inner(raw_input, fallback_name, &mut generate_id)
}

#[inline(never)]
fn parse_terminal_color_scheme_import_inner(
    raw_input: &str,
    fallback_name: Option<&str>,
    generate_id: &mut dyn FnMut() -> String,
) -> Result<TerminalColorSchemeImport, TerminalColorSchemeImportError> {
    let cleaned = raw_input.trim_start_matches('\u{feff}').trim();

    if cleaned.is_empty() {
        return Err(TerminalColorSchemeImportError::EmptyInput);
    }

    let fallback = fallback_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("Imported Terminal Theme");

    if cleaned.starts_with('{') || cleaned.starts_with('[') {
        return parse_windows_terminal_json(cleaned, fallback, generate_id);
    }

    parse_ghostty_scheme_text(cleaned, fallback, generate_id)
}

fn parse_windows_terminal_json(
    cleaned: &str,
    fallback_name: &str,
    generate_id: &mut dyn FnMut() -> String,
) -> Result<TerminalColorSchemeImport, TerminalColorSchemeImportError> {
    let parsed: Value = serde_json::from_str(cleaned)
        .map_err(|error| TerminalColorSchemeImportError::InvalidJson(error.to_string()))?;

    let raw_items: Vec<&Value> = match &parsed {
        Value::Array(items) => items.iter().collect(),
        Value::Object(map) => match map.get("schemes").and_then(Value::as_array) {
            Some(schemes) => schemes.iter().collect(),
            None => vec![&parsed],
        },
        _ => vec![&parsed],
    };

    let mut schemes = Vec::new();

    for (index, item) in raw_items.iter().enumerate() {
        let item_fallback = if raw_items.len() > 1 {
            format!("{fallback_name} {}", index + 1)
        } else {
            fallback_name.to_string()
        };

        if let Some(scheme) = normalize_json_scheme_object(item, &item_fallback, generate_id) {
            schemes.push(scheme);
        }
    }

    if schemes.is_empty() {
        return Err(TerminalColorSchemeImportError::NoValidJsonSchemes);
    }

    Ok(TerminalColorSchemeImport {
        format: TerminalColorSchemeImportFormat::WindowsTerminal,
        schemes,
    })
}

fn normalize_json_scheme_object(
    candidate: &Value,
    fallback_name: &str,
    generate_id: &mut dyn FnMut() -> String,
) -> Option<TerminalColorScheme> {
    let record = candidate.as_object()?;
    let background = pick_record_color(record, &["background", "bg"])?;
    let foreground = pick_record_color(record, &["foreground", "fg"])?;

    let appearance = match record.get("appearance").and_then(Value::as_str) {
        Some("light") => ThemeAppearance::Light,
        Some("dark") => ThemeAppearance::Dark,
        _ => detect_terminal_scheme_appearance(&background),
    };

    let baseline = baseline_scheme(appearance);

    let raw_name = record
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");

    let name = truncate_scheme_name(if raw_name.is_empty() {
        fallback_name
    } else {
        raw_name
    });

    let cursor_color = pick_record_color(record, &["cursorColor", "cursor", "cursor-color"])
        .unwrap_or_else(|| foreground.clone());

    let selection_background = pick_record_color(
        record,
        &[
            "selectionBackground",
            "selection",
            "selectionBg",
            "selection-background",
        ],
    )
    .unwrap_or_else(|| baseline.selection_background.clone());

    Some(TerminalColorScheme {
        id: generate_id(),
        name,
        appearance,
        source: TerminalColorSchemeSource::Custom,
        background,
        foreground,
        cursor_color,
        selection_background,
        black: pick_record_color(record, &["black"]).unwrap_or_else(|| baseline.black.clone()),
        red: pick_record_color(record, &["red"]).unwrap_or_else(|| baseline.red.clone()),
        green: pick_record_color(record, &["green"]).unwrap_or_else(|| baseline.green.clone()),
        yellow: pick_record_color(record, &["yellow"]).unwrap_or_else(|| baseline.yellow.clone()),
        blue: pick_record_color(record, &["blue"]).unwrap_or_else(|| baseline.blue.clone()),
        purple: pick_record_color(record, &["purple", "magenta"])
            .unwrap_or_else(|| baseline.purple.clone()),
        cyan: pick_record_color(record, &["cyan"]).unwrap_or_else(|| baseline.cyan.clone()),
        white: pick_record_color(record, &["white"]).unwrap_or_else(|| baseline.white.clone()),
        bright_black: pick_record_color(record, &["brightBlack"])
            .unwrap_or_else(|| baseline.bright_black.clone()),
        bright_red: pick_record_color(record, &["brightRed"])
            .unwrap_or_else(|| baseline.bright_red.clone()),
        bright_green: pick_record_color(record, &["brightGreen"])
            .unwrap_or_else(|| baseline.bright_green.clone()),
        bright_yellow: pick_record_color(record, &["brightYellow"])
            .unwrap_or_else(|| baseline.bright_yellow.clone()),
        bright_blue: pick_record_color(record, &["brightBlue"])
            .unwrap_or_else(|| baseline.bright_blue.clone()),
        bright_purple: pick_record_color(record, &["brightPurple", "brightMagenta"])
            .unwrap_or_else(|| baseline.bright_purple.clone()),
        bright_cyan: pick_record_color(record, &["brightCyan"])
            .unwrap_or_else(|| baseline.bright_cyan.clone()),
        bright_white: pick_record_color(record, &["brightWhite"])
            .unwrap_or_else(|| baseline.bright_white.clone()),
    })
}

fn parse_ghostty_scheme_text(
    raw: &str,
    fallback_name: &str,
    generate_id: &mut dyn FnMut() -> String,
) -> Result<TerminalColorSchemeImport, TerminalColorSchemeImportError> {
    let mut palette_entries: BTreeMap<usize, String> = BTreeMap::new();
    let mut background: Option<String> = None;
    let mut foreground: Option<String> = None;
    let mut cursor_color: Option<String> = None;
    let mut selection_background: Option<String> = None;
    let mut parsed_name: Option<String> = None;

    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();

        if trimmed.is_empty() {
            continue;
        }

        if let Some(comment) = trimmed.strip_prefix('#') {
            if parsed_name.is_none()
                && let Some((label, value)) = comment.split_once(':')
                && label.trim().eq_ignore_ascii_case("name")
            {
                let name = value.trim();

                if !name.is_empty() {
                    parsed_name = Some(name.to_string());
                }
            }

            continue;
        }

        let Some((raw_key, raw_value)) = trimmed.split_once('=') else {
            continue;
        };

        let key = raw_key.trim().to_ascii_lowercase();
        let value = raw_value.trim();

        if key == "palette" {
            if let Some((slot_raw, hex_raw)) = value.split_once('=')
                && let Ok(slot) = slot_raw.trim().parse::<usize>()
                && slot < 16
                && let Some(hex) = normalize_hex_color(hex_raw)
            {
                palette_entries.insert(slot, hex);
            }

            continue;
        }

        let Some(hex) = normalize_hex_color(value) else {
            continue;
        };

        match key.as_str() {
            "background" => background = Some(hex),
            "foreground" => foreground = Some(hex),
            "cursor-color" | "cursor_color" => cursor_color = Some(hex),
            "selection-background" | "selection_background" => selection_background = Some(hex),
            _ => {}
        }
    }

    let (Some(background), Some(foreground)) = (background, foreground) else {
        return Err(TerminalColorSchemeImportError::UnrecognizedFormat);
    };

    let appearance = detect_terminal_scheme_appearance(&background);
    let baseline = baseline_scheme(appearance);
    let name = truncate_scheme_name(parsed_name.as_deref().unwrap_or(fallback_name));

    let palette = |slot: usize, default: &str| {
        palette_entries
            .get(&slot)
            .cloned()
            .unwrap_or_else(|| default.to_string())
    };

    let scheme = TerminalColorScheme {
        id: generate_id(),
        name,
        appearance,
        source: TerminalColorSchemeSource::Custom,
        background,
        foreground: foreground.clone(),
        cursor_color: cursor_color.unwrap_or(foreground),
        selection_background: selection_background
            .unwrap_or_else(|| baseline.selection_background.clone()),
        black: palette(0, &baseline.black),
        red: palette(1, &baseline.red),
        green: palette(2, &baseline.green),
        yellow: palette(3, &baseline.yellow),
        blue: palette(4, &baseline.blue),
        purple: palette(5, &baseline.purple),
        cyan: palette(6, &baseline.cyan),
        white: palette(7, &baseline.white),
        bright_black: palette(8, &baseline.bright_black),
        bright_red: palette(9, &baseline.bright_red),
        bright_green: palette(10, &baseline.bright_green),
        bright_yellow: palette(11, &baseline.bright_yellow),
        bright_blue: palette(12, &baseline.bright_blue),
        bright_purple: palette(13, &baseline.bright_purple),
        bright_cyan: palette(14, &baseline.bright_cyan),
        bright_white: palette(15, &baseline.bright_white),
    };

    Ok(TerminalColorSchemeImport {
        format: TerminalColorSchemeImportFormat::Ghostty,
        schemes: vec![scheme],
    })
}

fn pick_record_color(record: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(raw) = record.get(*key).and_then(Value::as_str)
            && let Some(normalized) = normalize_hex_color(raw)
        {
            return Some(normalized);
        }
    }

    None
}

fn truncate_scheme_name(raw: &str) -> String {
    raw.trim()
        .chars()
        .take(TERMINAL_SCHEME_NAME_MAX_LEN)
        .collect()
}

fn baseline_scheme(appearance: ThemeAppearance) -> &'static TerminalColorScheme {
    let schemes = builtin_terminal_color_schemes();

    match appearance {
        ThemeAppearance::Dark => &schemes[0],
        ThemeAppearance::Light => schemes
            .iter()
            .find(|scheme| scheme.id == "builtin:github-light")
            .unwrap_or(&schemes[0]),
    }
}

struct BuiltinSchemeSpec {
    id: &'static str,
    name: &'static str,
    appearance: ThemeAppearance,
    background: &'static str,
    foreground: &'static str,
    cursor_color: &'static str,
    selection_background: &'static str,
    ansi: [&'static str; 16],
}

fn build_builtin_schemes() -> Vec<TerminalColorScheme> {
    let specs = [
        BuiltinSchemeSpec {
            id: "builtin:tokyo-night",
            name: "Tokyo Night",
            appearance: ThemeAppearance::Dark,
            background: "#1a1b26",
            foreground: "#c0caf5",
            cursor_color: "#c0caf5",
            selection_background: "#33467c",
            ansi: [
                "#15161e", "#f7768e", "#9ece6a", "#e0af68", "#7aa2f7", "#bb9af7", "#7dcfff",
                "#a9b1d6", "#414868", "#f7768e", "#9ece6a", "#e0af68", "#7aa2f7", "#bb9af7",
                "#7dcfff", "#c0caf5",
            ],
        },
        BuiltinSchemeSpec {
            id: "builtin:catppuccin-mocha",
            name: "Catppuccin Mocha",
            appearance: ThemeAppearance::Dark,
            background: "#1e1e2e",
            foreground: "#cdd6f4",
            cursor_color: "#f5e0dc",
            selection_background: "#585b70",
            ansi: [
                "#45475a", "#f38ba8", "#a6e3a1", "#f9e2af", "#89b4fa", "#f5c2e7", "#94e2d5",
                "#bac2de", "#585b70", "#f38ba8", "#a6e3a1", "#f9e2af", "#89b4fa", "#f5c2e7",
                "#94e2d5", "#a6adc8",
            ],
        },
        BuiltinSchemeSpec {
            id: "builtin:one-dark",
            name: "One Dark",
            appearance: ThemeAppearance::Dark,
            background: "#282c34",
            foreground: "#abb2bf",
            cursor_color: "#528bff",
            selection_background: "#3e4451",
            ansi: [
                "#282c34", "#e06c75", "#98c379", "#e5c07b", "#61afef", "#c678dd", "#56b6c2",
                "#dcdfe4", "#5c6370", "#e06c75", "#98c379", "#e5c07b", "#61afef", "#c678dd",
                "#56b6c2", "#ffffff",
            ],
        },
        BuiltinSchemeSpec {
            id: "builtin:dracula",
            name: "Dracula",
            appearance: ThemeAppearance::Dark,
            background: "#282a36",
            foreground: "#f8f8f2",
            cursor_color: "#f8f8f2",
            selection_background: "#44475a",
            ansi: [
                "#21222c", "#ff5555", "#50fa7b", "#f1fa8c", "#bd93f9", "#ff79c6", "#8be9fd",
                "#f8f8f2", "#6272a4", "#ff6e6e", "#69ff94", "#ffffa5", "#d6acff", "#ff92df",
                "#a4ffff", "#ffffff",
            ],
        },
        BuiltinSchemeSpec {
            id: "builtin:nord",
            name: "Nord",
            appearance: ThemeAppearance::Dark,
            background: "#2e3440",
            foreground: "#d8dee9",
            cursor_color: "#d8dee9",
            selection_background: "#4c566a",
            ansi: [
                "#3b4252", "#bf616a", "#a3be8c", "#ebcb8b", "#81a1c1", "#b48ead", "#88c0d0",
                "#e5e9f0", "#4c566a", "#bf616a", "#a3be8c", "#ebcb8b", "#81a1c1", "#b48ead",
                "#8fbcbb", "#eceff4",
            ],
        },
        BuiltinSchemeSpec {
            id: "builtin:gruvbox-dark",
            name: "Gruvbox Dark",
            appearance: ThemeAppearance::Dark,
            background: "#282828",
            foreground: "#ebdbb2",
            cursor_color: "#ebdbb2",
            selection_background: "#504945",
            ansi: [
                "#282828", "#cc241d", "#98971a", "#d79921", "#458588", "#b16286", "#689d6a",
                "#a89984", "#928374", "#fb4934", "#b8bb26", "#fabd2f", "#83a598", "#d3869b",
                "#8ec07c", "#ebdbb2",
            ],
        },
        BuiltinSchemeSpec {
            id: "builtin:solarized-dark",
            name: "Solarized Dark",
            appearance: ThemeAppearance::Dark,
            background: "#002b36",
            foreground: "#839496",
            cursor_color: "#93a1a1",
            selection_background: "#073642",
            ansi: [
                "#073642", "#dc322f", "#859900", "#b58900", "#268bd2", "#d33682", "#2aa198",
                "#eee8d5", "#586e75", "#cb4b16", "#586e75", "#657b83", "#839496", "#6c71c4",
                "#93a1a1", "#fdf6e3",
            ],
        },
        BuiltinSchemeSpec {
            id: "builtin:rose-pine",
            name: "Rosé Pine",
            appearance: ThemeAppearance::Dark,
            background: "#191724",
            foreground: "#e0def4",
            cursor_color: "#524f67",
            selection_background: "#403d52",
            ansi: [
                "#26233a", "#eb6f92", "#31748f", "#f6c177", "#9ccfd8", "#c4a7e7", "#ebbcba",
                "#e0def4", "#6e6a86", "#eb6f92", "#31748f", "#f6c177", "#9ccfd8", "#c4a7e7",
                "#ebbcba", "#e0def4",
            ],
        },
        BuiltinSchemeSpec {
            id: "builtin:campbell",
            name: "Campbell",
            appearance: ThemeAppearance::Dark,
            background: "#0c0c0c",
            foreground: "#cccccc",
            cursor_color: "#ffffff",
            selection_background: "#264f78",
            ansi: [
                "#0c0c0c", "#c50f1f", "#13a10e", "#c19c00", "#0037da", "#881798", "#3a96dd",
                "#cccccc", "#767676", "#e74856", "#16c60c", "#f9f1a5", "#3b78ff", "#b4009e",
                "#61d6d6", "#f2f2f2",
            ],
        },
        BuiltinSchemeSpec {
            id: "builtin:github-light",
            name: "GitHub Light",
            appearance: ThemeAppearance::Light,
            background: "#ffffff",
            foreground: "#24292f",
            cursor_color: "#0969da",
            selection_background: "#ddf4ff",
            ansi: [
                "#24292f", "#cf222e", "#116329", "#4d2d00", "#0969da", "#8250df", "#1b7c83",
                "#6e7781", "#57606a", "#a40e26", "#1a7f37", "#633c01", "#218bff", "#a475f9",
                "#3192aa", "#8c959f",
            ],
        },
        BuiltinSchemeSpec {
            id: "builtin:catppuccin-latte",
            name: "Catppuccin Latte",
            appearance: ThemeAppearance::Light,
            background: "#eff1f5",
            foreground: "#4c4f69",
            cursor_color: "#dc8a78",
            selection_background: "#acb0be",
            ansi: [
                "#5c5f77", "#d20f39", "#40a02b", "#df8e1d", "#1e66f5", "#ea76cb", "#179299",
                "#acb0be", "#6c6f85", "#d20f39", "#40a02b", "#df8e1d", "#1e66f5", "#ea76cb",
                "#179299", "#bcc0cc",
            ],
        },
        BuiltinSchemeSpec {
            id: "builtin:one-light",
            name: "One Light",
            appearance: ThemeAppearance::Light,
            background: "#fafafa",
            foreground: "#383a42",
            cursor_color: "#526eff",
            selection_background: "#e5e5e6",
            ansi: [
                "#383a42", "#e45649", "#50a14f", "#c18401", "#4078f2", "#a626a4", "#0184bc",
                "#a0a1a7", "#4f525e", "#e06c75", "#98c379", "#e5c07b", "#61afef", "#c678dd",
                "#56b6c2", "#ffffff",
            ],
        },
        BuiltinSchemeSpec {
            id: "builtin:solarized-light",
            name: "Solarized Light",
            appearance: ThemeAppearance::Light,
            background: "#fdf6e3",
            foreground: "#657b83",
            cursor_color: "#586e75",
            selection_background: "#eee8d5",
            ansi: [
                "#073642", "#dc322f", "#859900", "#b58900", "#268bd2", "#d33682", "#2aa198",
                "#eee8d5", "#002b36", "#cb4b16", "#586e75", "#657b83", "#839496", "#6c71c4",
                "#93a1a1", "#fdf6e3",
            ],
        },
        BuiltinSchemeSpec {
            id: "builtin:gruvbox-light",
            name: "Gruvbox Light",
            appearance: ThemeAppearance::Light,
            background: "#fbf1c7",
            foreground: "#3c3836",
            cursor_color: "#3c3836",
            selection_background: "#d5c4a1",
            ansi: [
                "#fbf1c7", "#cc241d", "#98971a", "#d79921", "#458588", "#b16286", "#689d6a",
                "#7c6f64", "#928374", "#9d0006", "#79740e", "#b57614", "#076678", "#8f3f71",
                "#427b58", "#3c3836",
            ],
        },
    ];

    specs
        .into_iter()
        .map(|spec| TerminalColorScheme {
            id: spec.id.to_string(),
            name: spec.name.to_string(),
            appearance: spec.appearance,
            source: TerminalColorSchemeSource::Builtin,
            background: spec.background.to_string(),
            foreground: spec.foreground.to_string(),
            cursor_color: spec.cursor_color.to_string(),
            selection_background: spec.selection_background.to_string(),
            black: spec.ansi[0].to_string(),
            red: spec.ansi[1].to_string(),
            green: spec.ansi[2].to_string(),
            yellow: spec.ansi[3].to_string(),
            blue: spec.ansi[4].to_string(),
            purple: spec.ansi[5].to_string(),
            cyan: spec.ansi[6].to_string(),
            white: spec.ansi[7].to_string(),
            bright_black: spec.ansi[8].to_string(),
            bright_red: spec.ansi[9].to_string(),
            bright_green: spec.ansi[10].to_string(),
            bright_yellow: spec.ansi[11].to_string(),
            bright_blue: spec.ansi[12].to_string(),
            bright_purple: spec.ansi[13].to_string(),
            bright_cyan: spec.ansi[14].to_string(),
            bright_white: spec.ansi[15].to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_have_expected_counts_and_valid_colors() {
        let builtins = builtin_terminal_color_schemes();

        assert_eq!(builtins.len(), 14);
        assert_eq!(
            builtins
                .iter()
                .filter(|scheme| scheme.appearance == ThemeAppearance::Dark)
                .count(),
            9
        );
        assert_eq!(
            builtins
                .iter()
                .filter(|scheme| scheme.appearance == ThemeAppearance::Light)
                .count(),
            5
        );

        for scheme in builtins {
            assert_eq!(
                normalize_hex_color(&scheme.background).as_deref(),
                Some(scheme.background.as_str())
            );
            assert_eq!(
                normalize_hex_color(&scheme.foreground).as_deref(),
                Some(scheme.foreground.as_str())
            );
        }
    }

    #[test]
    fn resolution_priority_handles_profile_global_and_follow_app() {
        let custom = create_custom_terminal_color_scheme(
            &builtin_terminal_color_schemes()[0],
            "custom:my-theme",
            "My Theme",
        );

        let custom_slice = [custom.clone()];

        // Profile explicit follow-app overrides global dark slot.
        let resolved = resolve_effective_terminal_color_scheme(&ResolveTerminalColorSchemeParams {
            app_appearance: ThemeAppearance::Dark,
            light_scheme_id: "builtin:github-light",
            dark_scheme_id: "builtin:dracula",
            profile_scheme_id: Some(TERMINAL_COLOR_SCHEME_FOLLOW_APP),
            custom_schemes: &custom_slice,
        });

        assert!(resolved.is_none());

        // Profile custom scheme beats global slot.
        let resolved = resolve_effective_terminal_color_scheme(&ResolveTerminalColorSchemeParams {
            app_appearance: ThemeAppearance::Light,
            light_scheme_id: "builtin:github-light",
            dark_scheme_id: "builtin:dracula",
            profile_scheme_id: Some("custom:my-theme"),
            custom_schemes: &custom_slice,
        });

        assert_eq!(
            resolved.as_ref().map(|s| s.id.as_str()),
            Some("custom:my-theme")
        );

        // Deleted profile scheme gracefully falls through to active appearance global slot.
        let resolved = resolve_effective_terminal_color_scheme(&ResolveTerminalColorSchemeParams {
            app_appearance: ThemeAppearance::Light,
            light_scheme_id: "builtin:catppuccin-latte",
            dark_scheme_id: "builtin:dracula",
            profile_scheme_id: Some("custom:deleted"),
            custom_schemes: &custom_slice,
        });

        assert_eq!(
            resolved.as_ref().map(|s| s.id.as_str()),
            Some("builtin:catppuccin-latte")
        );
    }

    #[test]
    fn imports_windows_terminal_json_and_ghostty_formats_and_exports_json() {
        let wt_raw = r##"{
            "schemes": [
                {
                    "name": "Acme Dark",
                    "bg": "#101218",
                    "fg": "e6edf3",
                    "magenta": "#d2a8ff",
                    "brightMagenta": "#f0c6ff"
                }
            ]
        }"##;

        let mut seq = 0u32;

        let imported = parse_terminal_color_scheme_import(wt_raw, None, || {
            seq += 1;

            format!("custom:{seq}")
        })
        .expect("import wt json");

        assert_eq!(
            imported.format,
            TerminalColorSchemeImportFormat::WindowsTerminal
        );
        assert_eq!(imported.schemes.len(), 1);
        assert_eq!(imported.schemes[0].name, "Acme Dark");
        assert_eq!(imported.schemes[0].background, "#101218");
        assert_eq!(imported.schemes[0].foreground, "#e6edf3");
        assert_eq!(imported.schemes[0].purple, "#d2a8ff");
        assert_eq!(imported.schemes[0].bright_purple, "#f0c6ff");
        assert_eq!(imported.schemes[0].appearance, ThemeAppearance::Dark);

        let exported = export_terminal_color_scheme_to_json(&imported.schemes[0]);

        let roundtrip =
            parse_terminal_color_scheme_import(&exported, None, || "custom:rt".to_string())
                .expect("roundtrip export");

        assert_eq!(
            roundtrip.schemes[0].background,
            imported.schemes[0].background
        );
        assert_eq!(roundtrip.schemes[0].purple, imported.schemes[0].purple);

        let ghostty_raw = "\u{feff}# name: Paper Light\nbackground = #fbfbfd\nforeground = #1c1e26\ncursor-color = #0066cc\npalette = 1=#cc2222\npalette = 12=3366ff\n";

        let ghostty =
            parse_terminal_color_scheme_import(ghostty_raw, Some("Fallback"), || "custom:g".into())
                .expect("import ghostty");

        assert_eq!(ghostty.format, TerminalColorSchemeImportFormat::Ghostty);
        assert_eq!(ghostty.schemes[0].name, "Paper Light");
        assert_eq!(ghostty.schemes[0].appearance, ThemeAppearance::Light);
        assert_eq!(ghostty.schemes[0].red, "#cc2222");
        assert_eq!(ghostty.schemes[0].bright_blue, "#3366ff");
    }

    #[test]
    fn rejects_empty_or_invalid_scheme_imports() {
        assert_eq!(
            parse_terminal_color_scheme_import("   ", None, || "id".into()),
            Err(TerminalColorSchemeImportError::EmptyInput)
        );
        assert!(matches!(
            parse_terminal_color_scheme_import("{ bad json", None, || "id".into()),
            Err(TerminalColorSchemeImportError::InvalidJson(_))
        ));
        assert_eq!(
            parse_terminal_color_scheme_import(r#"{"name":"NoColors"}"#, None, || "id".into()),
            Err(TerminalColorSchemeImportError::NoValidJsonSchemes)
        );
        assert_eq!(
            parse_terminal_color_scheme_import("not a theme", None, || "id".into()),
            Err(TerminalColorSchemeImportError::UnrecognizedFormat)
        );
    }

    #[test]
    fn collect_unique_terminal_color_schemes_dedups_builtins_and_customs_in_order() {
        let builtins = builtin_terminal_color_schemes();
        let colliding = create_custom_terminal_color_scheme(&builtins[0], &builtins[0].id, "Dup");
        let custom_a = create_custom_terminal_color_scheme(&builtins[0], "custom:a", "Custom A");

        let custom_a_dup =
            create_custom_terminal_color_scheme(&builtins[0], "custom:a", "Custom A 2");

        let custom_b = create_custom_terminal_color_scheme(&builtins[0], "custom:b", "Custom B");

        let custom = [colliding, custom_a, custom_a_dup, custom_b];
        let collected = collect_unique_terminal_color_schemes(&custom);

        assert_eq!(collected.len(), builtins.len() + 2);
        assert_eq!(collected[0].id, builtins[0].id);
        assert_eq!(collected[builtins.len()].id, "custom:a");
        assert_eq!(collected[builtins.len()].name, "Custom A");
        assert_eq!(collected[builtins.len() + 1].id, "custom:b");
    }
}
