use nmd_protocol::chat::{
    QuestionField, QuestionFieldKind, QuestionOption, fold_optional_freeform_fields,
};
use serde_json::{Map, Value};

/// Truncates `text` to at most `max_chars` Unicode scalar values without splitting UTF-8 code points.
pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }

    text.chars().take(max_chars).collect()
}

/// Validates that `url` uses `http://` or `https://` and extracts a non-empty host suitable
/// for displaying in URL elicitation prompts.
pub(crate) fn validate_http_url_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;

    let authority = rest.split('/').next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");

    let host = if host_port.starts_with('[') {
        host_port.split(']').next().map(|h| format!("{h}]"))?
    } else {
        host_port.split(':').next()?.to_string()
    };

    if host.trim().is_empty() {
        None
    } else {
        Some(host)
    }
}

/// Parses an MCP/ACP/Claude/Codex JSON Schema `object` (`properties`, `required`, `enum`,
/// `enumNames`, `oneOf`, `anyOf`, `default`, length/item bounds) into normalized `QuestionField`s.
pub(crate) fn parse_json_schema_form_fields(schema: &Value) -> Vec<QuestionField> {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };

    let required_keys: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let mut fields = Vec::new();

    for (field_id, field_schema) in props {
        let Some(obj) = field_schema.as_object() else {
            continue;
        };

        let prompt = obj
            .get("description")
            .or_else(|| obj.get("title"))
            .and_then(Value::as_str)
            .filter(|val| !val.trim().is_empty())
            .unwrap_or(field_id)
            .to_string();

        let header = obj.get("title").and_then(Value::as_str).map(str::to_string);
        let schema_type = obj.get("type").and_then(Value::as_str).unwrap_or("string");

        let (input_kind, options) = match schema_type {
            "boolean" => (QuestionFieldKind::Boolean, Vec::new()),
            "integer" => (QuestionFieldKind::Integer, Vec::new()),
            "number" => (QuestionFieldKind::Number, Vec::new()),
            "array" => {
                let choices = obj
                    .get("items")
                    .and_then(Value::as_object)
                    .map(extract_schema_choices)
                    .unwrap_or_default();

                (QuestionFieldKind::MultiSelect, choices)
            }
            _ => {
                let choices = extract_schema_choices(obj);

                if choices.is_empty() {
                    (QuestionFieldKind::Text, Vec::new())
                } else {
                    (QuestionFieldKind::SingleSelect, choices)
                }
            }
        };

        let default_value = obj.get("default").and_then(|val| match val {
            Value::String(s) => Some(s.clone()),
            Value::Bool(b) => Some(b.to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });

        let min_length = obj
            .get("minLength")
            .and_then(Value::as_u64)
            .and_then(|val| u32::try_from(val).ok());

        let min_items = obj
            .get("minItems")
            .and_then(Value::as_u64)
            .and_then(|val| u32::try_from(val).ok());

        let max_items = obj
            .get("maxItems")
            .and_then(Value::as_u64)
            .and_then(|val| u32::try_from(val).ok());

        fields.push(QuestionField {
            id: field_id.clone(),
            header,
            prompt,
            input_kind,
            options,
            required: required_keys.contains(&field_id.as_str()),
            allow_other: false,
            other_field_id: None,
            other_placeholder: None,
            default_value,
            min_length,
            min_items,
            max_items,
        });
    }

    fold_optional_freeform_fields(fields)
}

fn extract_schema_choices(obj: &Map<String, Value>) -> Vec<QuestionOption> {
    if let Some(one_of) = obj
        .get("oneOf")
        .or_else(|| obj.get("anyOf"))
        .and_then(Value::as_array)
    {
        let mut parsed = Vec::new();

        for item in one_of {
            let Some(item_obj) = item.as_object() else {
                continue;
            };

            let Some(const_val) = item_obj.get("const").and_then(Value::as_str) else {
                continue;
            };

            let label = item_obj
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(const_val)
                .to_string();

            parsed.push(QuestionOption {
                id: const_val.to_string(),
                label,
                description: item_obj
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                recommended: None,
            });
        }

        if !parsed.is_empty() {
            return parsed;
        }
    }

    let Some(values) = obj.get("enum").and_then(Value::as_array) else {
        return Vec::new();
    };

    let labels = obj.get("enumNames").and_then(Value::as_array);

    values
        .iter()
        .enumerate()
        .filter_map(|(index, val)| {
            let id = val.as_str()?;

            let label = labels
                .and_then(|arr| arr.get(index))
                .and_then(Value::as_str)
                .unwrap_or(id);

            Some(QuestionOption {
                id: id.to_string(),
                label: label.to_string(),
                description: None,
                recommended: None,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn truncate_chars_preserves_multibyte_boundaries() {
        assert_eq!(truncate_chars("你好世界", 2), "你好");
        assert_eq!(truncate_chars("abc", 5), "abc");
    }

    #[test]
    fn validate_http_url_host_accepts_http_and_rejects_other_schemes() {
        assert_eq!(
            validate_http_url_host("https://user@example.com:8443/oauth"),
            Some("example.com".to_string())
        );
        assert_eq!(
            validate_http_url_host("http://[::1]:3000/callback"),
            Some("[::1]".to_string())
        );
        assert_eq!(validate_http_url_host("javascript:alert(1)"), None);
        assert_eq!(validate_http_url_host("https:///missing-host"), None);
    }

    #[test]
    fn parse_json_schema_form_fields_supports_enums_one_of_booleans_and_bounds() {
        let schema = json!({
            "type": "object",
            "required": ["env", "confirm"],
            "properties": {
                "env": {
                    "type": "string",
                    "title": "Environment",
                    "oneOf": [
                        { "const": "prod", "title": "Production", "description": "Live cluster" },
                        { "const": "staging", "title": "Staging" }
                    ],
                    "default": "staging"
                },
                "confirm": {
                    "type": "boolean",
                    "description": "Proceed with deploy?"
                },
                "tags": {
                    "type": "array",
                    "items": {
                        "type": "string",
                        "enum": ["fast", "canary"],
                        "enumNames": ["Fast Track", "Canary"]
                    },
                    "minItems": 1,
                    "maxItems": 2
                }
            }
        });

        let fields = parse_json_schema_form_fields(&schema);

        assert_eq!(fields.len(), 3);

        let env_field = fields.iter().find(|f| f.id == "env").expect("env field");

        assert_eq!(env_field.input_kind, QuestionFieldKind::SingleSelect);
        assert!(env_field.required);
        assert_eq!(env_field.default_value.as_deref(), Some("staging"));
        assert_eq!(env_field.options.len(), 2);
        assert_eq!(env_field.options[0].label, "Production");

        let confirm = fields.iter().find(|f| f.id == "confirm").expect("confirm");

        assert_eq!(confirm.input_kind, QuestionFieldKind::Boolean);
        assert!(confirm.required);

        let tags = fields.iter().find(|f| f.id == "tags").expect("tags");

        assert_eq!(tags.input_kind, QuestionFieldKind::MultiSelect);
        assert_eq!(tags.min_items, Some(1));
        assert_eq!(tags.max_items, Some(2));
        assert_eq!(tags.options[0].label, "Fast Track");
    }
}
