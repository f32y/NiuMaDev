//! Lightweight `serde_json::Map`-based deserialization helpers for tagged enums and wide structs.
//!
//! Each type delegates its generic `Deserialize::deserialize<D>` to a single non-generic
//! `#[inline(never)]` `from_json_map(Map<String, Value>) -> Result<Self, serde_json::Error>`
//! function so the variant dispatch and field extraction are compiled once instead of being
//! monomorphized per `Deserializer` (`StrRead`, `SliceRead`, `Value`, `ContentDeserializer`).

use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer, Error as _};
use serde_json::{Map, Value};

/// Deserializes any JSON object into a `serde_json::Map<String, Value>` and feeds it to a
/// non-generic `from_json_map` function so tagged-enum dispatch is compiled once.
pub fn deserialize_with_map<'de, D, T>(
    deserializer: D,
    decode: fn(Map<String, Value>) -> Result<T, serde_json::Error>,
) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
{
    let map = Map::<String, Value>::deserialize(deserializer)?;
    decode(map).map_err(D::Error::custom)
}

/// Removes a required string discriminant field from `map`.
#[inline(never)]
pub fn take_tag(
    map: &mut Map<String, Value>,
    field: &'static str,
) -> Result<String, serde_json::Error> {
    take_req_string(map, field)
}

/// Removes a required string field from `map`.
#[inline(never)]
pub fn take_req_string(
    map: &mut Map<String, Value>,
    field: &'static str,
) -> Result<String, serde_json::Error> {
    match map.remove(field) {
        Some(Value::String(s)) => Ok(s),
        Some(_) => Err(serde_json::Error::custom(format_args!(
            "expected string for field `{field}`"
        ))),
        None => Err(serde_json::Error::missing_field(field)),
    }
}

/// Deserializes `map` as a JSON object into `T`.
#[inline(never)]
pub fn from_object<T: DeserializeOwned>(map: Map<String, Value>) -> Result<T, serde_json::Error> {
    serde_json::from_value(Value::Object(map))
}

/// Removes and deserializes a required field from `map`.
#[inline(never)]
pub fn take_req<T: DeserializeOwned>(
    map: &mut Map<String, Value>,
    field: &'static str,
) -> Result<T, serde_json::Error> {
    let value = map
        .remove(field)
        .ok_or_else(|| serde_json::Error::missing_field(field))?;
    serde_json::from_value(value)
}

/// Removes and deserializes an optional field from `map` (treating missing or `null` as `None`).
#[inline(never)]
pub fn take_opt<T: DeserializeOwned>(
    map: &mut Map<String, Value>,
    field: &'static str,
) -> Result<Option<T>, serde_json::Error> {
    match map.remove(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value).map(Some),
    }
}

/// Removes and deserializes a field with `#[serde(default)]` semantics (missing -> `T::default()`).
#[inline(never)]
pub fn take_default<T: DeserializeOwned + Default>(
    map: &mut Map<String, Value>,
    field: &'static str,
) -> Result<T, serde_json::Error> {
    match map.remove(field) {
        None => Ok(T::default()),
        Some(value) => serde_json::from_value(value),
    }
}

/// Builds a standard `unknown variant` serde_json error without inlining formatting code into every
/// enum dispatch match.
#[inline(never)]
pub fn unknown_variant(variant: &str, expected: &'static [&'static str]) -> serde_json::Error {
    serde_json::Error::unknown_variant(variant, expected)
}
