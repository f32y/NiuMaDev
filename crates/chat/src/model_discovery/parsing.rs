//! Strict JSON capability parsers and URL builders for custom-endpoint model discovery.

use std::collections::HashSet;

use nmd_protocol::provider::{DiscoveredProviderModel, ModelOptionChoice, ModelOptionDescriptor};
use nmd_storage::provider::{format_thought_level_label, thought_level_sort_rank};
use serde_json::{Map, Value};
use url::Url;

use crate::utils::{extract_str_any, extract_str_ref_any};

/// Extracts concrete reasoning-effort choices strictly from capability fields returned
/// by the endpoint. Returns `None` when the endpoint omits effort metadata or only
/// reports a boolean thinking flag without concrete level names.
pub(crate) fn extract_strict_thought_options(
    obj: &Map<String, Value>,
) -> Option<Vec<ModelOptionDescriptor>> {
    let default_hint = extract_default_effort_hint(obj);

    let choices = extract_effort_choices_from_object(obj, default_hint.as_deref())?;

    if choices.is_empty() {
        return None;
    }

    Some(vec![ModelOptionDescriptor::Select {
        id: "thought_level".to_string(),
        label: "Effort".to_string(),
        description: None,
        choices,
    }])
}

fn extract_default_effort_hint(obj: &Map<String, Value>) -> Option<String> {
    if let Some(val) = extract_str_any(
        obj,
        &[
            "defaultReasoningEffort",
            "default_reasoning_effort",
            "defaultEffort",
            "default_effort",
            "defaultThinkingLevel",
            "default_thinking_level",
        ],
    ) {
        return Some(val);
    }

    for nested_key in ["reasoning", "thinking", "thinkingConfig", "capabilities"] {
        if let Some(nested) = obj.get(nested_key).and_then(Value::as_object)
            && let Some(val) = extract_str_any(
                nested,
                &[
                    "defaultEffort",
                    "default_effort",
                    "defaultReasoningEffort",
                    "default_reasoning_effort",
                    "defaultLevel",
                    "default_level",
                    "default",
                ],
            )
        {
            return Some(val);
        }
    }

    None
}

fn extract_effort_choices_from_object(
    obj: &Map<String, Value>,
    default_hint: Option<&str>,
) -> Option<Vec<ModelOptionChoice>> {
    // 1. Anthropic `capabilities.effort` map (booleans or `{ supported: bool }`).
    if let Some(caps) = obj.get("capabilities").and_then(Value::as_object) {
        if let Some(effort_val) = caps.get("effort").or_else(|| caps.get("efforts"))
            && let Some(choices) = parse_effort_collection(effort_val, default_hint)
        {
            return Some(choices);
        }

        for key in [
            "supportedEfforts",
            "supported_efforts",
            "supportedEffortLevels",
            "supported_effort_levels",
            "reasoningEfforts",
            "reasoning_efforts",
        ] {
            if let Some(val) = caps.get(key)
                && let Some(choices) = parse_effort_collection(val, default_hint)
            {
                return Some(choices);
            }
        }
    }

    // 2. Top-level effort arrays/maps (Codex, Anthropic CLI proxies, OpenAI gateways).
    for key in [
        "supportedReasoningEfforts",
        "supported_reasoning_efforts",
        "supportedEffortLevels",
        "supported_effort_levels",
        "supportedEfforts",
        "supported_efforts",
        "reasoningEfforts",
        "reasoning_efforts",
        "effortLevels",
        "effort_levels",
        "supportedThinkingLevels",
        "supported_thinking_levels",
        "thinkingLevels",
        "thinking_levels",
    ] {
        if let Some(val) = obj.get(key)
            && let Some(choices) = parse_effort_collection(val, default_hint)
        {
            return Some(choices);
        }
    }

    // 3. Nested `reasoning` / `thinking` / `thinkingConfig` objects with concrete effort lists.
    for nested_key in ["reasoning", "thinking", "thinkingConfig", "thinking_config"] {
        if let Some(nested) = obj.get(nested_key).and_then(Value::as_object) {
            let nested_default =
                extract_default_effort_hint(nested).or_else(|| default_hint.map(str::to_string));

            for key in [
                "supportedEfforts",
                "supported_efforts",
                "supportedReasoningEfforts",
                "supported_reasoning_efforts",
                "supportedLevels",
                "supported_levels",
                "effortLevels",
                "effort_levels",
                "efforts",
                "levels",
            ] {
                if let Some(val) = nested.get(key)
                    && let Some(choices) = parse_effort_collection(val, nested_default.as_deref())
                {
                    return Some(choices);
                }
            }
        }
    }

    None
}

fn parse_effort_collection(
    value: &Value,
    default_hint: Option<&str>,
) -> Option<Vec<ModelOptionChoice>> {
    let mut raw_choices: Vec<ModelOptionChoice> = Vec::new();

    match value {
        Value::Array(items) => {
            for item in items {
                if let Some(choice) = parse_effort_array_item(item, default_hint) {
                    raw_choices.push(choice);
                }
            }
        }
        Value::Object(map) => {
            for (key, entry_val) in map {
                if let Some(choice) = parse_effort_map_entry(key, entry_val, default_hint) {
                    raw_choices.push(choice);
                }
            }
        }
        _ => return None,
    }

    let normalized = dedupe_and_sort_effort_choices(raw_choices, default_hint);

    (!normalized.is_empty()).then_some(normalized)
}

fn parse_effort_array_item(item: &Value, default_hint: Option<&str>) -> Option<ModelOptionChoice> {
    if let Some(raw) = item.as_str().map(str::trim).filter(|val| !val.is_empty()) {
        return Some(ModelOptionChoice {
            value: raw.to_string(),
            label: format_thought_level_label(raw),
            description: None,
            is_default: default_hint.map(|def| def.eq_ignore_ascii_case(raw)),
        });
    }

    let obj = item.as_object()?;

    if obj.get("supported").and_then(Value::as_bool) == Some(false) {
        return None;
    }

    let raw_value = extract_str_ref_any(
        obj,
        &[
            "reasoningEffort",
            "reasoning_effort",
            "value",
            "id",
            "effort",
            "level",
        ],
    )?;

    let label = extract_str_any(obj, &["label", "name", "displayName", "display_name"])
        .unwrap_or_else(|| format_thought_level_label(raw_value));

    let description = extract_str_any(obj, &["description"]);

    let is_default = obj
        .get("isDefault")
        .or_else(|| obj.get("is_default"))
        .or_else(|| obj.get("default"))
        .and_then(Value::as_bool)
        .or_else(|| default_hint.map(|def| def.eq_ignore_ascii_case(raw_value)));

    Some(ModelOptionChoice {
        value: raw_value.to_string(),
        label,
        description,
        is_default,
    })
}

fn parse_effort_map_entry(
    key: &str,
    entry_val: &Value,
    default_hint: Option<&str>,
) -> Option<ModelOptionChoice> {
    let trimmed_key = key.trim();

    if trimmed_key.is_empty() {
        return None;
    }

    // Ignore metadata keys in effort objects (for example Anthropic `{ supported: true, low: ... }`).
    if matches!(
        trimmed_key.to_ascii_lowercase().as_str(),
        "supported" | "default" | "default_effort" | "defaulteffort" | "type" | "types" | "enabled"
    ) {
        return None;
    }

    match entry_val {
        Value::Bool(true) => Some(ModelOptionChoice {
            value: trimmed_key.to_string(),
            label: format_thought_level_label(trimmed_key),
            description: None,
            is_default: default_hint.map(|def| def.eq_ignore_ascii_case(trimmed_key)),
        }),
        Value::Bool(false) => None,
        Value::Null => {
            // DSH / YAML-style `off: null` marks "off" as supported without a payload override.
            trimmed_key
                .eq_ignore_ascii_case("off")
                .then(|| ModelOptionChoice {
                    value: trimmed_key.to_string(),
                    label: format_thought_level_label(trimmed_key),
                    description: None,
                    is_default: default_hint.map(|def| def.eq_ignore_ascii_case(trimmed_key)),
                })
        }
        Value::String(val) => {
            let trimmed_val = val.trim();

            let chosen = if trimmed_val.is_empty() {
                trimmed_key
            } else {
                trimmed_val
            };

            Some(ModelOptionChoice {
                value: chosen.to_string(),
                label: format_thought_level_label(chosen),
                description: None,
                is_default: default_hint.map(|def| {
                    def.eq_ignore_ascii_case(chosen) || def.eq_ignore_ascii_case(trimmed_key)
                }),
            })
        }
        Value::Object(nested) => {
            let supported = nested.get("supported").and_then(Value::as_bool);

            if supported != Some(true) {
                return None;
            }

            let label = extract_str_any(nested, &["label", "name", "displayName", "display_name"])
                .unwrap_or_else(|| format_thought_level_label(trimmed_key));

            let description = extract_str_any(nested, &["description"]);

            let is_default = nested
                .get("isDefault")
                .or_else(|| nested.get("is_default"))
                .or_else(|| nested.get("default"))
                .and_then(Value::as_bool)
                .or_else(|| default_hint.map(|def| def.eq_ignore_ascii_case(trimmed_key)));

            Some(ModelOptionChoice {
                value: trimmed_key.to_string(),
                label,
                description,
                is_default,
            })
        }
        _ => None,
    }
}

fn dedupe_and_sort_effort_choices(
    choices: Vec<ModelOptionChoice>,
    default_hint: Option<&str>,
) -> Vec<ModelOptionChoice> {
    let mut seen = HashSet::new();
    let mut indexed: Vec<(usize, ModelOptionChoice)> = Vec::new();

    for (idx, mut choice) in choices.into_iter().enumerate() {
        let norm_key = choice.value.trim().to_ascii_lowercase();

        if norm_key.is_empty() || !seen.insert(norm_key) {
            continue;
        }

        if choice.is_default.is_none()
            && let Some(def) = default_hint
        {
            choice.is_default = Some(def.eq_ignore_ascii_case(&choice.value));
        }

        indexed.push((idx, choice));
    }

    indexed.sort_by(|(idx_a, a), (idx_b, b)| {
        thought_level_sort_rank(&a.value)
            .cmp(&thought_level_sort_rank(&b.value))
            .then_with(|| idx_a.cmp(idx_b))
    });

    indexed.into_iter().map(|(_, choice)| choice).collect()
}

pub(crate) fn extract_model_name(obj: &Map<String, Value>, fallback_slug: &str) -> String {
    extract_str_ref_any(obj, &["displayName", "display_name", "name"])
        .unwrap_or(fallback_slug)
        .to_string()
}

pub(crate) fn extract_model_description(obj: &Map<String, Value>) -> Option<String> {
    extract_str_any(obj, &["description"])
}

pub(crate) fn extract_model_is_default(obj: &Map<String, Value>) -> Option<bool> {
    obj.get("isDefault")
        .or_else(|| obj.get("is_default"))
        .or_else(|| obj.get("isRecommended"))
        .and_then(Value::as_bool)
        .filter(|flag| *flag)
}

/// Filters out obvious non-chat utility models (embeddings, speech, image, moderation, rerank)
/// returned by generic OpenAI-compatible `/models` endpoints.
pub(crate) fn is_non_chat_openai_model(slug: &str, obj: &Map<String, Value>) -> bool {
    if obj.get("hidden").and_then(Value::as_bool) == Some(true) {
        return true;
    }

    if let Some(model_type) = extract_str_ref_any(obj, &["type", "mode"]) {
        let lower_type = model_type.to_ascii_lowercase();

        if matches!(lower_type.as_str(), "chat" | "responses") {
            return false;
        }

        if matches!(
            lower_type.as_str(),
            "embedding"
                | "embeddings"
                | "audio"
                | "image"
                | "moderation"
                | "rerank"
                | "tts"
                | "stt"
        ) {
            return true;
        }
    }

    if obj
        .get("capabilities")
        .and_then(Value::as_object)
        .and_then(|caps| caps.get("chat"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return false;
    }

    // Compare against the bare model id segment (after any vendor prefix like `openai/`).
    let bare = slug
        .rsplit_once('/')
        .map(|(_, tail)| tail)
        .unwrap_or(slug)
        .to_ascii_lowercase();

    const NON_CHAT_PREFIXES: &[&str] = &[
        "text-embedding",
        "embedding-",
        "whisper",
        "tts-",
        "dall-e",
        "gpt-image",
        "imagen-",
        "omni-moderation",
        "text-moderation",
        "babbage-",
        "davinci-",
        "rerank",
        "bge-",
        "sora-",
        "gpt-realtime",
    ];

    if NON_CHAT_PREFIXES
        .iter()
        .any(|prefix| bare.starts_with(prefix))
    {
        return true;
    }

    bare.contains("-embedding")
        || bare.contains("embedding-")
        || bare.ends_with("-tts")
        || bare.ends_with("-transcribe")
        || bare.contains("-transcribe-")
}

/// Normalizes a raw user-provided base URL string, stripping trailing slashes and verifying
/// that it uses `http` or `https`.
pub(crate) fn normalize_http_base_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim().trim_end_matches('/');

    if trimmed.is_empty() {
        return Err("Custom API endpoint URL is empty".to_string());
    }

    let parsed =
        Url::parse(trimmed).map_err(|err| format!("Invalid custom API endpoint URL: {err}"))?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "Unsupported custom API endpoint scheme '{}'; expected http or https",
            parsed.scheme()
        ));
    }

    if parsed.host_str().is_none() {
        return Err("Custom API endpoint URL is missing a host".to_string());
    }

    Ok(parsed)
}

fn last_non_empty_path_segment(url: &Url) -> Option<&str> {
    url.path_segments()
        .and_then(|mut segments| segments.rfind(|seg| !seg.is_empty()))
}

fn is_version_segment(segment: &str) -> bool {
    let lower = segment.to_ascii_lowercase();

    if let Some(rest) = lower.strip_prefix('v') {
        let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();

        if digits_len == 0 {
            return false;
        }

        let suffix = &rest[digits_len..];

        return suffix.is_empty() || matches!(suffix, "beta" | "alpha");
    }

    false
}

fn append_path_segments(base: &Url, extra: &[&str]) -> Url {
    let mut next = base.clone();

    if let Ok(mut segments) = next.path_segments_mut() {
        segments.pop_if_empty();

        for seg in extra {
            segments.push(seg);
        }
    }

    next
}

/// Builds candidate model-listing URLs for OpenAI-compatible endpoints.
/// When the base URL already ends with a version segment (such as `/v1` or `/v4`),
/// only `{base}/models` is tried; otherwise `{base}/v1/models` is tried first with
/// `{base}/models` as a 404 fallback.
pub(crate) fn build_openai_models_urls(base: &Url) -> Vec<Url> {
    match last_non_empty_path_segment(base) {
        Some(seg) if seg.eq_ignore_ascii_case("models") => vec![base.clone()],
        Some(seg) if is_version_segment(seg) => vec![append_path_segments(base, &["models"])],
        _ => vec![
            append_path_segments(base, &["v1", "models"]),
            append_path_segments(base, &["models"]),
        ],
    }
}

/// Builds candidate model-listing URLs for Anthropic Messages endpoints.
pub(crate) fn build_anthropic_models_urls(base: &Url) -> Vec<Url> {
    match last_non_empty_path_segment(base) {
        Some(seg) if seg.eq_ignore_ascii_case("models") => vec![base.clone()],
        Some(seg) if is_version_segment(seg) => vec![append_path_segments(base, &["models"])],
        _ => vec![
            append_path_segments(base, &["v1", "models"]),
            append_path_segments(base, &["models"]),
        ],
    }
}

/// Builds candidate model-listing URLs for Gemini Generative Language endpoints.
pub(crate) fn build_gemini_models_urls(base: &Url) -> Vec<Url> {
    match last_non_empty_path_segment(base) {
        Some(seg) if seg.eq_ignore_ascii_case("models") => vec![base.clone()],
        Some(seg) if is_version_segment(seg) => vec![append_path_segments(base, &["models"])],
        _ => vec![
            append_path_segments(base, &["v1beta", "models"]),
            append_path_segments(base, &["models"]),
        ],
    }
}

/// Builds the Cloud Code `fetchAvailableModels` endpoint URL.
pub(crate) fn build_cloud_code_models_url(base: &Url) -> Url {
    if base.path().contains(":fetchAvailableModels") {
        return base.clone();
    }

    append_path_segments(base, &["v1internal:fetchAvailableModels"])
}

pub(crate) fn push_unique_model(
    models: &mut Vec<DiscoveredProviderModel>,
    seen: &mut HashSet<String>,
    model: DiscoveredProviderModel,
) {
    if !model.slug.trim().is_empty() && seen.insert(model.slug.clone()) {
        models.push(model);
    }
}
