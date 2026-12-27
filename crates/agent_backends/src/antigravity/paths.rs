//! Local data root discovery and conversation identifier validation for Antigravity.

use std::collections::BTreeMap;
use std::env;
use std::path::PathBuf;

use nmd_agent_core::provider_env::get_env_value;
use nmd_platform::path::{resolve_home_dir, resolve_home_dir_from_lookup};

/// Returns candidate Antigravity data roots (both CLI and Desktop directories).
pub(crate) fn resolve_antigravity_roots(env_overrides: &BTreeMap<String, String>) -> Vec<PathBuf> {
    let mut roots = Vec::new();

    let mut push_unique = |path: PathBuf| {
        if !roots.iter().any(|existing| existing == &path) {
            roots.push(path);
        }
    };

    for key in ["AG_HOME", "ANTIGRAVITY_HOME"] {
        if let Some(val) = get_env_value(env_overrides, key)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            push_unique(PathBuf::from(val));
        }

        if let Ok(val) = env::var(key)
            && !val.trim().is_empty()
        {
            push_unique(PathBuf::from(val.trim()));
        }
    }

    if let Some(home_path) =
        resolve_home_dir_from_lookup(|key| get_env_value(env_overrides, key).map(str::to_string))
    {
        push_unique(home_path.join(".gemini").join("antigravity-cli"));
        push_unique(home_path.join(".gemini").join("antigravity"));
    }

    if let Some(home) = resolve_home_dir() {
        push_unique(home.join(".gemini").join("antigravity-cli"));
        push_unique(home.join(".gemini").join("antigravity"));
    }

    roots
}

pub(crate) fn is_valid_antigravity_id(id: &str) -> bool {
    let len = id.len();
    len > 0
        && len <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
