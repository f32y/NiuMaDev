//! Lenient Serde deserialization helpers for decoding external CLI and RPC JSON payloads.

use std::collections::HashSet;
use std::slice;

use serde::de::value::MapDeserializer;
use serde::de::{DeserializeOwned, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::time::parse_timestamp_ms;

/// Deserializes either a single value or an array of values into a uniform list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

impl<T> Default for OneOrMany<T> {
    fn default() -> Self {
        Self::Many(Vec::new())
    }
}

impl<T> OneOrMany<T> {
    pub fn into_vec(self) -> Vec<T> {
        match self {
            Self::One(item) => vec![item],
            Self::Many(items) => items,
        }
    }

    pub fn as_slice(&self) -> &[T] {
        match self {
            Self::One(item) => slice::from_ref(item),
            Self::Many(items) => items.as_slice(),
        }
    }
}

/// Deserializes a borrowed `serde_json::Value` into `T` without cloning the input tree.
pub fn parse_value_ref<T: DeserializeOwned>(value: &Value) -> Option<T> {
    T::deserialize(value).ok()
}

/// Deserializes a borrowed JSON object map into `T` without cloning keys or values.
pub fn parse_map_ref<T: DeserializeOwned>(map: &Map<String, Value>) -> Option<T> {
    let de = MapDeserializer::<_, serde_json::Error>::new(map.iter().map(|(k, v)| (k.as_str(), v)));
    T::deserialize(de).ok()
}

/// Deserializes an optional string, trimming whitespace and converting blank or non-string
/// values into `None`.
pub fn non_empty_trimmed<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string))
}

fn value_to_opt_u64(value: &Value) -> Option<u64> {
    if let Some(u) = value.as_u64() {
        return Some(u);
    }
    if let Some(i) = value.as_i64() {
        return u64::try_from(i).ok();
    }
    if let Some(f) = value.as_f64()
        && f.is_finite()
        && f >= 0.0
    {
        return Some(f.round() as u64);
    }

    if let Some(raw) = value.as_str() {
        let trimmed = raw.trim();

        if trimmed.is_empty() {
            return None;
        }
        if let Ok(u) = trimmed.parse::<u64>() {
            return Some(u);
        }
        if let Ok(f) = trimmed.replace(',', "").parse::<f64>()
            && f.is_finite()
            && f >= 0.0
        {
            return Some(f.round() as u64);
        }
    }

    None
}

fn value_to_opt_f64(value: &Value) -> Option<f64> {
    if let Some(f) = value.as_f64() {
        return f.is_finite().then_some(f);
    }

    if let Some(raw) = value.as_str() {
        let cleaned = raw.trim().replace(',', "");
        if cleaned.is_empty() {
            return None;
        }
        return cleaned.parse::<f64>().ok().filter(|f| f.is_finite());
    }

    None
}

/// Deserializes a non-negative integer from JSON numbers or numeric strings, returning `None`
/// for null, negative, or unparseable inputs.
pub fn lenient_opt_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(value_to_opt_u64(&value))
}

/// Deserializes a non-negative integer, falling back to `0` for null, negative, or invalid values.
pub fn lenient_u64<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(lenient_opt_u64(deserializer)?.unwrap_or(0))
}

/// Deserializes an optional non-negative `u32` from JSON numbers or numeric strings.
pub fn lenient_opt_u32<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(lenient_opt_u64(deserializer)?.and_then(|v| u32::try_from(v).ok()))
}

/// Deserializes an optional finite `f64` from JSON numbers or comma-formatted strings.
pub fn lenient_opt_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(value_to_opt_f64(&value))
}

/// Deserializes a non-negative finite `f64`, falling back to `0.0` for invalid or negative inputs.
pub fn lenient_non_negative_f64<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(lenient_opt_f64(deserializer)?
        .filter(|&v| v > 0.0)
        .unwrap_or(0.0))
}

/// Deserializes an optional boolean, treating non-boolean values as `None`.
pub fn lenient_opt_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(value.as_bool())
}

/// Deserializes a boolean, falling back to `false` for null or non-boolean values.
pub fn lenient_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(lenient_opt_bool(deserializer)?.unwrap_or(false))
}

/// Deserializes an epoch millisecond timestamp from RFC3339 strings or integer epoch values.
pub fn lenient_timestamp_ms<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(parse_timestamp_ms(&value))
}

/// Deserializes `T`, falling back to `T::default()` if the JSON field has an unexpected shape.
pub fn default_on_error<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = Value::deserialize(deserializer)?;
    Ok(T::deserialize(&value).unwrap_or_default())
}

/// Deserializes a JSON array while skipping individual entries that fail to decode.
pub fn lossy_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;

    let Some(items) = value.as_array() else {
        return Ok(Vec::new());
    };

    Ok(items
        .iter()
        .filter_map(|item| T::deserialize(item).ok())
        .collect())
}

/// Deserializes a list of trimmed, non-empty, deduplicated strings from a JSON array.
pub fn unique_non_empty_strings<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;

    let Some(items) = value.as_array() else {
        return Ok(Vec::new());
    };

    let mut seen = HashSet::new();
    let mut out = Vec::new();

    for item in items {
        if let Some(token) = item
            .as_str()
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string)
            && seen.insert(token.clone())
        {
            out.push(token);
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::json;

    use super::*;

    #[derive(Debug, Default, Deserialize, PartialEq)]
    struct Sample {
        #[serde(default, deserialize_with = "non_empty_trimmed")]
        name: Option<String>,
        #[serde(default, deserialize_with = "lenient_u64")]
        count: u64,
        #[serde(default, deserialize_with = "lenient_opt_f64")]
        balance: Option<f64>,
        #[serde(default, deserialize_with = "lenient_non_negative_f64")]
        cost: f64,
        #[serde(default, deserialize_with = "lenient_bool")]
        flag: bool,
        #[serde(default, deserialize_with = "lenient_timestamp_ms")]
        ts: Option<u64>,
        #[serde(default, deserialize_with = "unique_non_empty_strings")]
        tags: Vec<String>,
        #[serde(default, deserialize_with = "lossy_vec")]
        nums: Vec<u32>,
    }

    #[test]
    fn lenient_helpers_decode_messy_json_without_failing() {
        let raw = json!({
            "name": "  hello  ",
            "count": 42.6,
            "balance": "1,234.50",
            "cost": -9.0,
            "flag": "not-a-bool",
            "ts": 1_700_000_000,
            "tags": [" a ", "", "b", "a", 123],
            "nums": [1, "bad", 2, null, 3]
        });

        let parsed: Sample = parse_value_ref(&raw).expect("parse sample");
        assert_eq!(parsed.name.as_deref(), Some("hello"));
        assert_eq!(parsed.count, 43);
        assert_eq!(parsed.balance, Some(1234.5));
        assert_eq!(parsed.cost, 0.0);
        assert!(!parsed.flag);
        assert_eq!(parsed.ts, Some(1_700_000_000_000));
        assert_eq!(parsed.tags, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(parsed.nums, vec![1, 2, 3]);

        let obj = raw.as_object().expect("json object");
        let parsed_from_map: Sample = parse_map_ref(obj).expect("parse map");
        assert_eq!(parsed, parsed_from_map);
    }

    #[test]
    fn one_or_many_handles_scalar_and_list() {
        let single: OneOrMany<String> = serde_json::from_value(json!("solo")).expect("single");
        assert_eq!(single.into_vec(), vec!["solo"]);

        let many: OneOrMany<String> = serde_json::from_value(json!(["a", "b"])).expect("many");
        assert_eq!(many.into_vec(), vec!["a", "b"]);
    }
}
