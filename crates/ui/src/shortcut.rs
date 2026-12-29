//! OS-aware keyboard shortcut normalization, human-readable display formatting,
//! and captured GPUI `Keystroke` serialization.

use gpui::{Keystroke, Modifiers, OperatingSystem, SharedString};

/// Returns `true` when `os`'s primary shortcut modifier is held
/// (`Cmd` / `platform` on macOS, `Ctrl` on Windows and Linux).
pub const fn is_primary_modifier(mods: Modifiers, os: OperatingSystem) -> bool {
    if matches!(os, OperatingSystem::Mac) {
        mods.platform
    } else {
        mods.control
    }
}

/// Formats a primary-modifier shortcut label for `os` (`⌘C` on macOS, `Ctrl+C` elsewhere).
pub fn primary_shortcut_label(key: &str, os: OperatingSystem) -> SharedString {
    if matches!(os, OperatingSystem::Mac) {
        SharedString::from(format!("⌘{key}"))
    } else {
        SharedString::from(format!("Ctrl+{key}"))
    }
}

/// Normalizes persisted shortcuts (`mod+shift+o`, `secondary-k`, `mod+-`) to GPUI's syntax.
pub fn normalize_shortcut_spec(raw: &str) -> String {
    raw.split_whitespace()
        .filter_map(normalize_single_chord)
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize_single_chord(chord: &str) -> Option<String> {
    let trimmed = chord.trim();

    if trimmed.is_empty() {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();
    let mut parts: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let bytes = lower.as_bytes();

    for (index, &byte) in bytes.iter().enumerate() {
        if (byte == b'+' || byte == b'-') && index > start && index + 1 < bytes.len() {
            parts.push(&lower[start..index]);
            start = index + 1;
        }
    }

    if start < lower.len() {
        parts.push(&lower[start..]);
    }
    if parts.is_empty() {
        return None;
    }

    let key = *parts.last()?;
    let mut normalized = Vec::with_capacity(parts.len());

    for &modifier in &parts[..parts.len() - 1] {
        let mapped = match modifier {
            "mod" | "secondary" => "secondary",
            "cmd" | "meta" | "super" | "win" => "cmd",
            "ctrl" | "control" => "ctrl",
            "alt" | "option" | "opt" => "alt",
            "shift" => "shift",
            "fn" => "fn",
            other => other,
        };

        normalized.push(mapped);
    }

    normalized.push(key);

    Some(normalized.join("-"))
}

/// Formats a normalized GPUI keystroke spec as per-chord keycap tokens for `os`
/// (e.g. `[["Ctrl", "Shift", "M"]]` on Windows/Linux, `[["⇧", "⌘", "M"]]` on macOS).
pub fn format_shortcut_tokens_for_os(spec: &str, os: OperatingSystem) -> Option<Vec<Vec<String>>> {
    let normalized = normalize_shortcut_spec(spec);

    if normalized.is_empty() {
        return None;
    }

    let mut chords = Vec::new();

    for chord in normalized.split_whitespace() {
        let keystroke = Keystroke::parse_with_os(chord, os).ok()?;
        chords.push(format_single_keystroke_tokens(&keystroke, os));
    }

    (!chords.is_empty()).then_some(chords)
}

/// Splits a parsed GPUI [`Keystroke`] into individual OS-native keycap tokens.
pub fn format_single_keystroke_tokens(keystroke: &Keystroke, os: OperatingSystem) -> Vec<String> {
    let mut parts = Vec::with_capacity(5);

    if os == OperatingSystem::Mac {
        if keystroke.modifiers.function {
            parts.push("fn".to_string());
        }
        if keystroke.modifiers.control {
            parts.push("⌃".to_string());
        }
        if keystroke.modifiers.alt {
            parts.push("⌥".to_string());
        }
        if keystroke.modifiers.shift {
            parts.push("⇧".to_string());
        }
        if keystroke.modifiers.platform {
            parts.push("⌘".to_string());
        }

        parts.push(format_mac_key(&keystroke.key));

        return parts;
    }

    if keystroke.modifiers.control {
        parts.push("Ctrl".to_string());
    }
    if keystroke.modifiers.alt {
        parts.push("Alt".to_string());
    }
    if keystroke.modifiers.shift {
        parts.push("Shift".to_string());
    }

    if keystroke.modifiers.platform {
        parts.push(if os == OperatingSystem::Windows {
            "Win".to_string()
        } else {
            "Super".to_string()
        });
    }

    parts.push(format_standard_key(&keystroke.key));

    parts
}

/// Formats a normalized GPUI keystroke spec using native macOS symbols or Windows/Linux labels.
pub fn format_shortcut_for_os(spec: &str, os: OperatingSystem) -> Option<String> {
    let chords = format_shortcut_tokens_for_os(spec, os)?;
    let joiner = if os == OperatingSystem::Mac { "" } else { "+" };

    Some(
        chords
            .into_iter()
            .map(|tokens| tokens.join(joiner))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Formats a parsed GPUI [`Keystroke`] using native OS symbols or modifier labels.
pub fn format_single_keystroke(keystroke: &Keystroke, os: OperatingSystem) -> String {
    let tokens = format_single_keystroke_tokens(keystroke, os);

    if os == OperatingSystem::Mac {
        tokens.concat()
    } else {
        tokens.join("+")
    }
}

fn format_mac_key(key: &str) -> String {
    match key {
        "enter" => "↩".to_string(),
        "backspace" => "⌫".to_string(),
        "delete" => "⌦".to_string(),
        "escape" => "⎋".to_string(),
        "tab" => "⇥".to_string(),
        "space" => "␣".to_string(),
        "left" => "←".to_string(),
        "right" => "→".to_string(),
        "up" => "↑".to_string(),
        "down" => "↓".to_string(),
        other if other.len() == 1 => other.to_ascii_uppercase(),
        other if is_function_key(other) => other.to_ascii_uppercase(),
        other => other.to_string(),
    }
}

fn format_standard_key(key: &str) -> String {
    match key {
        "enter" => "Enter".to_string(),
        "backspace" => "Backspace".to_string(),
        "delete" => "Delete".to_string(),
        "escape" => "Esc".to_string(),
        "tab" => "Tab".to_string(),
        "space" => "Space".to_string(),
        "left" => "Left".to_string(),
        "right" => "Right".to_string(),
        "up" => "Up".to_string(),
        "down" => "Down".to_string(),
        other if other.len() == 1 => other.to_ascii_uppercase(),
        other if is_function_key(other) => other.to_ascii_uppercase(),
        other => other.to_string(),
    }
}

/// Converts a captured GPUI [`Keystroke`] into a persisted portable shortcut spec
/// (or `None` for bare modifiers / unmodified non-function keys).
pub fn keystroke_to_shortcut_spec(keystroke: &Keystroke, os: OperatingSystem) -> Option<String> {
    let key = keystroke.key.trim().to_ascii_lowercase();

    if key.is_empty()
        || matches!(
            key.as_str(),
            "shift" | "control" | "ctrl" | "alt" | "option" | "platform" | "cmd" | "meta" | "super"
        )
    {
        return None;
    }

    let is_mac = os == OperatingSystem::Mac;

    let has_secondary = if is_mac {
        keystroke.modifiers.platform
    } else {
        keystroke.modifiers.control
    };

    let has_other_mod = keystroke.modifiers.alt
        || if is_mac {
            keystroke.modifiers.control
        } else {
            keystroke.modifiers.platform
        };

    // Require at least one primary modifier unless it is a function key (F1..F24).
    if !has_secondary && !has_other_mod && !is_function_key(&key) {
        return None;
    }

    let mut parts: Vec<&str> = Vec::with_capacity(5);

    if keystroke.modifiers.function {
        parts.push("fn");
    }
    if has_secondary {
        parts.push("secondary");
    }

    if is_mac && keystroke.modifiers.control {
        parts.push("ctrl");
    } else if !is_mac && keystroke.modifiers.platform {
        parts.push("cmd");
    }

    if keystroke.modifiers.alt {
        parts.push("alt");
    }
    if keystroke.modifiers.shift {
        parts.push("shift");
    }

    parts.push(&key);
    let spec = parts.join("-");
    Keystroke::parse_with_os(&spec, os).ok()?;

    Some(spec)
}

/// Returns `true` when `key` is an ASCII function key token (`f1`..`f24`).
pub fn is_function_key(key: &str) -> bool {
    key.strip_prefix('f')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_formats_shortcuts_across_platforms() {
        assert_eq!(normalize_shortcut_spec("Mod+Shift+O"), "secondary-shift-o");
        assert_eq!(normalize_shortcut_spec("mod+-"), "secondary--");

        assert_eq!(
            format_shortcut_for_os("secondary-shift-k", OperatingSystem::Mac).as_deref(),
            Some("⇧⌘K")
        );
        assert_eq!(
            format_shortcut_for_os("secondary-shift-k", OperatingSystem::Windows).as_deref(),
            Some("Ctrl+Shift+K")
        );
        assert_eq!(
            format_shortcut_for_os("secondary-enter", OperatingSystem::Mac).as_deref(),
            Some("⌘↩")
        );
        assert_eq!(
            format_shortcut_for_os("secondary-enter", OperatingSystem::Linux).as_deref(),
            Some("Ctrl+Enter")
        );

        assert_eq!(
            format_shortcut_tokens_for_os("secondary-shift-k", OperatingSystem::Mac),
            Some(vec![vec![
                "⇧".to_string(),
                "⌘".to_string(),
                "K".to_string()
            ]])
        );
        assert_eq!(
            format_shortcut_tokens_for_os("secondary-shift-k", OperatingSystem::Windows),
            Some(vec![vec![
                "Ctrl".to_string(),
                "Shift".to_string(),
                "K".to_string()
            ]])
        );
        assert_eq!(
            format_shortcut_tokens_for_os("ctrl-k ctrl-c", OperatingSystem::Windows),
            Some(vec![
                vec!["Ctrl".to_string(), "K".to_string()],
                vec!["Ctrl".to_string(), "C".to_string()],
            ])
        );
    }

    #[test]
    fn keystroke_capture_rejects_bare_modifiers_and_normalizes_portable_specs() {
        let bare = Keystroke::parse_with_os("shift", OperatingSystem::Mac).unwrap();
        assert_eq!(
            keystroke_to_shortcut_spec(&bare, OperatingSystem::Mac),
            None
        );
        let mac_cmd_k = Keystroke::parse_with_os("cmd-k", OperatingSystem::Mac).unwrap();
        assert_eq!(
            keystroke_to_shortcut_spec(&mac_cmd_k, OperatingSystem::Mac).as_deref(),
            Some("secondary-k")
        );

        let win_ctrl_k = Keystroke::parse_with_os("ctrl-k", OperatingSystem::Windows).unwrap();
        assert_eq!(
            keystroke_to_shortcut_spec(&win_ctrl_k, OperatingSystem::Windows).as_deref(),
            Some("secondary-k")
        );
        let f5 = Keystroke::parse_with_os("f5", OperatingSystem::Linux).unwrap();
        assert_eq!(
            keystroke_to_shortcut_spec(&f5, OperatingSystem::Linux).as_deref(),
            Some("f5")
        );
    }
}
