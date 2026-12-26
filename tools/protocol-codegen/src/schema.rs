use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

pub(crate) const DEFS_PREFIX: &str = "#/$defs/";

#[derive(Clone, Copy, Debug)]
pub(crate) struct ProtocolConstants<'a> {
    pub(crate) remote_protocol_major: u32,
    pub(crate) ws_close_version_mismatch: u16,
    pub(crate) ws_close_pairing_failed: u16,
    pub(crate) ws_close_device_revoked: u16,
    pub(crate) ws_close_host_offline: u16,
    pub(crate) ws_close_keepalive_timeout: u16,
    pub(crate) ws_close_relay_quota: u16,
    pub(crate) mcp_allow_session_option_id: &'a str,
    pub(crate) mcp_allow_always_option_id: &'a str,
    pub(crate) html_render_document_csp: &'a str,
}

#[derive(Clone, Debug)]
pub(crate) struct TaggedUnion {
    pub(crate) tag_key: String,
    pub(crate) variants: Vec<TaggedVariant>,
    pub(crate) unknown_with_id: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct TaggedVariant {
    pub(crate) tag_value: String,
    pub(crate) payload: TaggedVariantPayload,
}

#[derive(Clone, Debug)]
pub(crate) enum TaggedVariantPayload {
    Unit,
    Ref(String),
    Fields {
        properties: Vec<(String, Value)>,
        required: BTreeSet<String>,
    },
}

pub(crate) fn extract_ref_name(schema: &Value) -> Option<&str> {
    schema
        .as_object()?
        .get("$ref")?
        .as_str()?
        .strip_prefix(DEFS_PREFIX)
}

pub(crate) fn extract_string_enum(schema: &Value) -> Option<Vec<&str>> {
    let obj = schema.as_object()?;

    if let Some(ty) = obj.get("type").and_then(Value::as_str)
        && ty != "string"
    {
        return None;
    }

    if let Some(values) = obj.get("enum").and_then(Value::as_array) {
        let mut out = Vec::with_capacity(values.len());

        for value in values {
            out.push(value.as_str()?);
        }

        return (!out.is_empty()).then_some(out);
    }

    if let Some(branches) = obj
        .get("oneOf")
        .or_else(|| obj.get("anyOf"))
        .and_then(Value::as_array)
        && !branches.is_empty()
    {
        let mut out = Vec::with_capacity(branches.len());

        for branch in branches {
            let branch_obj = branch.as_object()?;

            if let Some(ty) = branch_obj.get("type").and_then(Value::as_str)
                && ty != "string"
            {
                return None;
            }

            if let Some(constant) = branch_obj.get("const").and_then(Value::as_str) {
                out.push(constant);
            } else if let Some(values) = branch_obj.get("enum").and_then(Value::as_array) {
                if values.is_empty() {
                    return None;
                }

                for value in values {
                    out.push(value.as_str()?);
                }
            } else {
                return None;
            }
        }

        return (!out.is_empty()).then_some(out);
    }

    None
}

pub(crate) fn required_set(obj: &Map<String, Value>) -> BTreeSet<String> {
    obj.get("required")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn unwrap_nullable(schema: &Value) -> (Value, bool) {
    let Some(obj) = schema.as_object() else {
        return (schema.clone(), false);
    };

    if let Some(types) = obj.get("type").and_then(Value::as_array) {
        let has_null = types.iter().any(|t| t.as_str() == Some("null"));

        if has_null {
            let non_null: Vec<Value> = types
                .iter()
                .filter(|t| t.as_str() != Some("null"))
                .cloned()
                .collect();

            if non_null.len() == 1 {
                let mut cloned = obj.clone();
                cloned.insert("type".to_string(), non_null[0].clone());
                return (Value::Object(cloned), true);
            }
        }
    }

    for combinator in ["anyOf", "oneOf"] {
        if let Some(branches) = obj.get(combinator).and_then(Value::as_array) {
            let has_null = branches.iter().any(is_null_schema);

            if has_null {
                let non_null: Vec<&Value> = branches
                    .iter()
                    .filter(|branch| !is_null_schema(branch))
                    .collect();

                if non_null.len() == 1 {
                    let mut inner = non_null[0].clone();

                    if let Some(inner_obj) = inner.as_object_mut() {
                        for (key, value) in obj {
                            if key != combinator && !inner_obj.contains_key(key) {
                                inner_obj.insert(key.clone(), value.clone());
                            }
                        }
                    }

                    return (inner, true);
                }
            }
        }
    }

    (schema.clone(), false)
}

pub(crate) fn is_null_schema(schema: &Value) -> bool {
    schema
        .as_object()
        .is_some_and(|obj| obj.get("type").and_then(Value::as_str) == Some("null"))
}

pub(crate) fn extract_tagged_union(schema: &Value) -> Option<TaggedUnion> {
    let obj = schema.as_object()?;
    let branches = obj.get("oneOf")?.as_array()?;

    if branches.is_empty() {
        return None;
    }

    let first_props = branches[0].as_object()?.get("properties")?.as_object()?;

    let tag_key = first_props.iter().find_map(|(prop_name, prop_schema)| {
        let is_const_str = prop_schema
            .as_object()
            .and_then(|o| o.get("const"))
            .and_then(Value::as_str)
            .is_some();

        if !is_const_str {
            return None;
        }

        let all_have_const = branches.iter().all(|branch| {
            branch
                .as_object()
                .and_then(|b| b.get("properties"))
                .and_then(Value::as_object)
                .and_then(|props| props.get(prop_name))
                .and_then(Value::as_object)
                .and_then(|p| p.get("const"))
                .and_then(Value::as_str)
                .is_some()
        });

        all_have_const.then(|| prop_name.clone())
    })?;

    let mut variants = Vec::with_capacity(branches.len());

    for branch in branches {
        let branch_obj = branch.as_object()?;
        let props = branch_obj.get("properties")?.as_object()?;

        let tag_value = props
            .get(&tag_key)?
            .as_object()?
            .get("const")?
            .as_str()?
            .to_owned();

        let payload = if let Some(ref_name) = extract_ref_name(branch) {
            TaggedVariantPayload::Ref(ref_name.to_owned())
        } else {
            let mut fields = Vec::new();

            for (field_name, field_schema) in props {
                if field_name != &tag_key {
                    fields.push((field_name.clone(), field_schema.clone()));
                }
            }

            if fields.is_empty() {
                TaggedVariantPayload::Unit
            } else {
                let mut required = required_set(branch_obj);
                required.remove(&tag_key);

                TaggedVariantPayload::Fields {
                    properties: fields,
                    required,
                }
            }
        };

        variants.push(TaggedVariant { tag_value, payload });
    }

    let unknown_with_id = obj
        .get("x-swift-unknown-with-id")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Some(TaggedUnion {
        tag_key,
        variants,
        unknown_with_id,
    })
}

pub(crate) fn snake_to_camel(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut capitalize_next = false;

    for ch in input.chars() {
        if ch == '_' || ch == '-' {
            capitalize_next = true;
        } else if capitalize_next {
            for upper in ch.to_uppercase() {
                out.push(upper);
            }
            capitalize_next = false;
        } else {
            out.push(ch);
        }
    }

    out
}

pub(crate) fn collect_string_enum_variants(
    defs: &BTreeMap<String, Value>,
) -> BTreeMap<String, Vec<String>> {
    defs.iter()
        .filter_map(|(name, schema)| {
            extract_string_enum(schema).map(|variants| {
                (
                    name.clone(),
                    variants.into_iter().map(str::to_owned).collect(),
                )
            })
        })
        .collect()
}
