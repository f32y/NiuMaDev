//! Shared internal utilities used across multiple `nmd_chat` modules.

use serde_json::{Map, Value};

/// Returns the first non-empty trimmed string slice found for any key in `keys`.
pub(crate) fn extract_str_ref_any<'a>(
    obj: &'a Map<String, Value>,
    keys: &[&str],
) -> Option<&'a str> {
    for key in keys {
        if let Some(val) = obj
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            return Some(val);
        }
    }

    None
}

/// Returns the first non-empty trimmed string value found for any key in `keys`.
pub(crate) fn extract_str_any(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    extract_str_ref_any(obj, keys).map(str::to_string)
}

/// Extracts a JSON object from CLI stdout, tolerating leading/trailing banners, warnings,
/// NDJSON lines, or multi-line pretty-printed payloads.
pub(crate) fn parse_embedded_json_object(stdout: &str) -> Option<Map<String, Value>> {
    let trimmed = stdout.trim();

    if trimmed.is_empty() {
        return None;
    }

    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
        return Some(obj);
    }

    for line in trimmed.lines().rev() {
        let candidate = line.trim();

        if candidate.starts_with('{')
            && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(candidate)
        {
            return Some(obj);
        }
    }

    let first_brace = trimmed.find('{')?;
    let last_brace = trimmed.rfind('}')?;

    if last_brace > first_brace
        && let Ok(Value::Object(obj)) =
            serde_json::from_str::<Value>(&trimmed[first_brace..=last_brace])
    {
        return Some(obj);
    }

    None
}
