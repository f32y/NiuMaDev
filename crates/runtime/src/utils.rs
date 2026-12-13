//! Shared internal utilities used across multiple `nmd_runtime` modules.

use serde_json::{Map, Value};

/// Returns the first non-empty trimmed string value found for any key in `keys`.
pub(crate) fn extract_str_any(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(val) = obj
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            return Some(val.to_string());
        }
    }

    None
}
