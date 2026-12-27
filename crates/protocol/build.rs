use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::{env, fs};

use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawBrandEntry {
    id: String,
    #[serde(default)]
    icon_key: Option<String>,
    display_name: String,
    #[serde(default)]
    exact_aliases: Vec<String>,
    #[serde(default)]
    contains_aliases: Vec<String>,
    #[serde(default)]
    raw_contains_aliases: Vec<String>,
}

fn is_compact_alias(alias: &str) -> bool {
    !alias.is_empty()
        && !alias
            .chars()
            .any(|ch| matches!(ch, '-' | '_') || ch.is_whitespace() || ch.is_ascii_uppercase())
}

fn is_lowercase_alias(alias: &str) -> bool {
    !alias.is_empty() && !alias.chars().any(|ch| ch.is_ascii_uppercase())
}

fn format_str_slice(items: &[String]) -> String {
    if items.is_empty() {
        return "&[]".to_string();
    }

    let mut out = String::from("&[");

    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        let _ = write!(&mut out, "{item:?}");
    }

    out.push(']');

    out
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let catalog_path = manifest_dir.join("../../assets/harnesses/brand_catalog.json");

    println!("cargo::rerun-if-changed=../../assets/harnesses/brand_catalog.json");

    let raw_json = fs::read_to_string(&catalog_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", catalog_path.display()));
    let entries: Vec<RawBrandEntry> = serde_json::from_str(&raw_json)
        .unwrap_or_else(|err| panic!("failed to parse {}: {err}", catalog_path.display()));

    let mut code = String::from("pub const BRAND_CATALOG: &[BrandCatalogEntry] = &[\n");
    let mut seen_ids = HashSet::new();

    for entry in &entries {
        assert!(
            !entry.id.trim().is_empty(),
            "brand_catalog entry id cannot be empty"
        );
        assert!(
            seen_ids.insert(entry.id.as_str()),
            "brand_catalog duplicate entry id `{}`",
            entry.id
        );
        assert!(
            !entry.display_name.trim().is_empty(),
            "brand_catalog entry `{}` displayName cannot be empty",
            entry.id
        );

        for alias in &entry.exact_aliases {
            assert!(
                is_compact_alias(alias),
                "brand_catalog entry `{}` exactAlias `{alias}` must be non-empty compact ASCII lowercase",
                entry.id
            );
        }

        for alias in &entry.contains_aliases {
            assert!(
                is_compact_alias(alias),
                "brand_catalog entry `{}` containsAlias `{alias}` must be non-empty compact ASCII lowercase",
                entry.id
            );
        }

        for alias in &entry.raw_contains_aliases {
            assert!(
                is_lowercase_alias(alias),
                "brand_catalog entry `{}` rawContainsAlias `{alias}` must be non-empty lowercase",
                entry.id
            );
        }

        let icon_expr = match &entry.icon_key {
            Some(key) => format!("Some({key:?})"),
            None => "None".to_string(),
        };

        let _ = writeln!(
            &mut code,
            "    BrandCatalogEntry {{\n        id: {:?},\n        icon_key: {icon_expr},\n        display_name: {:?},\n        exact_aliases: {},\n        contains_aliases: {},\n        raw_contains_aliases: {},\n    }},",
            entry.id,
            entry.display_name,
            format_str_slice(&entry.exact_aliases),
            format_str_slice(&entry.contains_aliases),
            format_str_slice(&entry.raw_contains_aliases),
        );
    }

    code.push_str("];\n");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let out_file = out_dir.join("brand_catalog_generated.rs");
    fs::write(&out_file, code)
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", out_file.display()));
}
