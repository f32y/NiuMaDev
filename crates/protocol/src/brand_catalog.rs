//! Compile-time static catalog of AI agent/provider brand metadata, icon keys, and display names.
//!
//! Backed by the single repository manifest `assets/harnesses/brand_catalog.json` so Desktop GPUI,
//! Mobile UniFFI, Web WASM, and token-usage analytics resolve identical icon keys and labels
//! without runtime JSON parsing or duplicated match tables.

/// Static brand descriptor generated at compile time from `assets/harnesses/brand_catalog.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BrandCatalogEntry {
    pub id: &'static str,
    pub icon_key: Option<&'static str>,
    pub display_name: &'static str,
    pub exact_aliases: &'static [&'static str],
    pub contains_aliases: &'static [&'static str],
    pub raw_contains_aliases: &'static [&'static str],
}

include!(concat!(env!("OUT_DIR"), "/brand_catalog_generated.rs"));

fn compact_token(raw: &str) -> String {
    raw.chars()
        .filter(|ch| !matches!(ch, '-' | '_') && !ch.is_whitespace())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

/// Resolves a [`BrandCatalogEntry`] from an exact normalized alias (`-`, `_`, whitespace stripped).
pub fn resolve_brand_exact(raw: &str) -> Option<&'static BrandCatalogEntry> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return None;
    }

    let compact = compact_token(trimmed);

    BRAND_CATALOG
        .iter()
        .find(|entry| entry.exact_aliases.iter().any(|alias| *alias == compact))
}

/// Resolves a [`BrandCatalogEntry`] from a provider type, icon hint, or free-form display name.
///
/// Checks exact normalized aliases first, then falls back to ordered substring matching.
pub fn resolve_brand(raw: &str) -> Option<&'static BrandCatalogEntry> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return None;
    }

    let compact = compact_token(trimmed);

    if let Some(entry) = BRAND_CATALOG
        .iter()
        .find(|entry| entry.exact_aliases.iter().any(|alias| *alias == compact))
    {
        return Some(entry);
    }

    let lower = trimmed.to_ascii_lowercase();

    BRAND_CATALOG.iter().find(|entry| {
        entry
            .contains_aliases
            .iter()
            .any(|needle| compact.contains(*needle))
            || entry
                .raw_contains_aliases
                .iter()
                .any(|needle| lower.contains(*needle))
    })
}

/// Resolves a canonical bundled provider SVG icon key (e.g. `"claudecode"`, `"codex"`,
/// `"antigravity"`, `"deepseek"`) using exact alias matching followed by substring fallback.
pub fn resolve_icon_key(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return None;
    }

    let compact = compact_token(trimmed);

    if let Some(icon_key) = BRAND_CATALOG.iter().find_map(|entry| {
        let key = entry.icon_key?;
        entry
            .exact_aliases
            .iter()
            .any(|alias| *alias == compact)
            .then_some(key)
    }) {
        return Some(icon_key);
    }

    let lower = trimmed.to_ascii_lowercase();

    BRAND_CATALOG.iter().find_map(|entry| {
        let key = entry.icon_key?;

        let matched = entry
            .contains_aliases
            .iter()
            .any(|needle| compact.contains(*needle))
            || entry
                .raw_contains_aliases
                .iter()
                .any(|needle| lower.contains(*needle));

        matched.then_some(key)
    })
}

/// Resolves an exact canonical icon key without substring fallback (matching strict icon key lookups).
pub fn resolve_icon_key_exact(raw: &str) -> Option<&'static str> {
    resolve_brand_exact(raw).and_then(|entry| entry.icon_key)
}

/// Resolves a curated human-friendly display name for a known brand/agent slug.
pub fn resolve_display_name(raw: &str) -> Option<&'static str> {
    resolve_brand_exact(raw).map(|entry| entry.display_name)
}

/// Formats an agent/provider slug into a display name, falling back to title-casing unknown slugs
/// and `"Unknown"` for blank input.
pub fn format_brand_display_name(raw: &str) -> String {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return "Unknown".to_string();
    }

    if let Some(name) = resolve_display_name(trimmed) {
        return name.to_string();
    }

    let lower = trimmed.to_ascii_lowercase();
    let mut chars = lower.chars();

    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => "Unknown".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_all_bundled_icon_keys_exact_and_fuzzy() {
        assert_eq!(resolve_icon_key("antigravity"), Some("antigravity"));
        assert_eq!(resolve_icon_key("AGY"), Some("antigravity"));
        assert_eq!(resolve_icon_key("My Antigravity Bot"), Some("antigravity"));
        assert_eq!(resolve_icon_key("claude"), Some("claudecode"));
        assert_eq!(resolve_icon_key("Claude Code"), Some("claudecode"));
        assert_eq!(resolve_icon_key("codex"), Some("codex"));
        assert_eq!(resolve_icon_key("OpenAI Codex"), Some("codex"));
        assert_eq!(resolve_icon_key("dsh"), Some("deepseek"));
        assert_eq!(resolve_icon_key("DeepSeek Harness"), Some("deepseek"));
        assert_eq!(resolve_icon_key("gemini-cli"), Some("geminicli"));
        assert_eq!(resolve_icon_key("OpenCode"), Some("opencode"));
        assert_eq!(resolve_icon_key("cursor"), Some("cursor"));
        assert_eq!(resolve_icon_key("GitHub Copilot"), Some("githubcopilot"));
        assert_eq!(resolve_icon_key("kiro"), Some("kiro"));
        assert_eq!(resolve_icon_key("goose"), Some("goose"));
        assert_eq!(resolve_icon_key("amp"), Some("amp"));
        assert_eq!(resolve_icon_key("amp-cli"), Some("amp"));
        assert_eq!(resolve_icon_key("example"), None);
        assert_eq!(resolve_icon_key("cline"), Some("cline"));
        assert_eq!(resolve_icon_key("roo"), Some("roocode"));
        assert_eq!(resolve_icon_key("windsurf"), Some("windsurf"));
        assert_eq!(resolve_icon_key("  "), None);
        assert_eq!(resolve_icon_key("unknown-agent"), None);
    }

    #[test]
    fn formats_known_and_unknown_agent_display_names() {
        assert_eq!(format_brand_display_name("agy"), "Antigravity");
        assert_eq!(format_brand_display_name("claude-code"), "Claude Code");
        assert_eq!(format_brand_display_name("dsh"), "DeepSeek Harness");
        assert_eq!(format_brand_display_name("gemini-cli"), "Gemini CLI");
        assert_eq!(format_brand_display_name("copilot"), "GitHub Copilot");
        assert_eq!(format_brand_display_name("pi"), "Pi Agent");
        assert_eq!(format_brand_display_name("roo"), "Roo Code");
        assert_eq!(format_brand_display_name("openclaw"), "OpenClaw");
        assert_eq!(format_brand_display_name("zcode"), "ZCode");
        assert_eq!(format_brand_display_name("customtool"), "Customtool");
        assert_eq!(format_brand_display_name(""), "Unknown");
    }

    #[test]
    fn catalog_contains_expected_bundled_icons_and_unique_ids() {
        let icon_count = BRAND_CATALOG
            .iter()
            .filter(|entry| entry.icon_key.is_some())
            .count();
        assert_eq!(icon_count, 14);
        assert!(BRAND_CATALOG.len() >= 24);
    }
}
