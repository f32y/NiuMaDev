//! Strict JSON capability parsers and URL builders for custom-endpoint model discovery.

pub(crate) use nmd_agent_core::provider_env::normalize_http_base_url;

use std::collections::HashSet;

use nmd_agent_core::json_serde::{
    default_on_error, lenient_bool, lenient_opt_bool, non_empty_trimmed, parse_map_ref,
    parse_value_ref,
};
use nmd_agent_core::utils::extract_str_any;
use nmd_protocol::provider::{DiscoveredProviderModel, ModelOptionChoice, ModelOptionDescriptor};
use nmd_storage::provider::{format_thought_level_label, thought_level_sort_rank};
use serde::Deserialize;
use serde_json::{Map, Value};
use url::Url;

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

fn find_effort_choices(
    map: &Map<String, Value>,
    keys: &[&str],
    default_hint: Option<&str>,
) -> Option<Vec<ModelOptionChoice>> {
    keys.iter()
        .filter_map(|key| map.get(*key))
        .find_map(|val| parse_effort_collection(val, default_hint))
}

fn extract_effort_choices_from_object(
    obj: &Map<String, Value>,
    default_hint: Option<&str>,
) -> Option<Vec<ModelOptionChoice>> {
    // 1. Anthropic `capabilities.effort` map (booleans or `{ supported: bool }`).
    if let Some(caps) = obj.get("capabilities").and_then(Value::as_object)
        && let Some(choices) = find_effort_choices(
            caps,
            &[
                "effort",
                "efforts",
                "supportedEfforts",
                "supported_efforts",
                "supportedEffortLevels",
                "supported_effort_levels",
                "reasoningEfforts",
                "reasoning_efforts",
            ],
            default_hint,
        )
    {
        return Some(choices);
    }

    // 2. Top-level effort arrays/maps (Codex, Anthropic CLI proxies, OpenAI gateways).
    if let Some(choices) = find_effort_choices(
        obj,
        &[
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
        ],
        default_hint,
    ) {
        return Some(choices);
    }

    // 3. Nested `reasoning` / `thinking` / `thinkingConfig` objects with concrete effort lists.
    for nested_key in ["reasoning", "thinking", "thinkingConfig", "thinking_config"] {
        if let Some(nested) = obj.get(nested_key).and_then(Value::as_object) {
            let nested_default =
                extract_default_effort_hint(nested).or_else(|| default_hint.map(str::to_string));

            if let Some(choices) = find_effort_choices(
                nested,
                &[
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
                ],
                nested_default.as_deref(),
            ) {
                return Some(choices);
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

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawEffortObject {
    #[serde(deserialize_with = "lenient_opt_bool")]
    supported: Option<bool>,
    #[serde(alias = "reasoning_effort", deserialize_with = "non_empty_trimmed")]
    reasoning_effort: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    value: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    id: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    effort: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    level: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    label: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    name: Option<String>,
    #[serde(alias = "display_name", deserialize_with = "non_empty_trimmed")]
    display_name: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    description: Option<String>,
    #[serde(alias = "is_default", deserialize_with = "lenient_opt_bool")]
    is_default: Option<bool>,
    #[serde(deserialize_with = "lenient_opt_bool")]
    default: Option<bool>,
}

impl RawEffortObject {
    fn resolve_value(&self) -> Option<&str> {
        self.reasoning_effort
            .as_deref()
            .or(self.value.as_deref())
            .or(self.id.as_deref())
            .or(self.effort.as_deref())
            .or(self.level.as_deref())
    }

    fn into_choice(self, value: String, default_hint: Option<&str>) -> ModelOptionChoice {
        let label = self
            .label
            .or(self.name)
            .or(self.display_name)
            .unwrap_or_else(|| format_thought_level_label(&value));

        let is_default = self
            .is_default
            .or(self.default)
            .or_else(|| default_hint.map(|def| def.eq_ignore_ascii_case(&value)));

        ModelOptionChoice {
            value,
            label,
            description: self.description,
            is_default,
        }
    }
}

fn simple_effort_choice(value: &str, default_hint: Option<&str>) -> ModelOptionChoice {
    ModelOptionChoice {
        value: value.to_string(),
        label: format_thought_level_label(value),
        description: None,
        is_default: default_hint.map(|def| def.eq_ignore_ascii_case(value)),
    }
}

fn parse_effort_array_item(item: &Value, default_hint: Option<&str>) -> Option<ModelOptionChoice> {
    if let Some(raw) = item.as_str().map(str::trim).filter(|val| !val.is_empty()) {
        return Some(simple_effort_choice(raw, default_hint));
    }

    let raw = parse_value_ref::<RawEffortObject>(item)?;

    if raw.supported == Some(false) {
        return None;
    }

    let value = raw.resolve_value()?.to_string();
    Some(raw.into_choice(value, default_hint))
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
        Value::Bool(true) => Some(simple_effort_choice(trimmed_key, default_hint)),
        Value::Bool(false) => None,
        Value::Null => {
            // DSH / YAML-style `off: null` marks "off" as supported without a payload override.
            trimmed_key
                .eq_ignore_ascii_case("off")
                .then(|| simple_effort_choice(trimmed_key, default_hint))
        }
        Value::String(val) => {
            let trimmed_val = val.trim();

            let chosen = if trimmed_val.is_empty() {
                trimmed_key
            } else {
                trimmed_val
            };

            let mut choice = simple_effort_choice(chosen, default_hint);
            choice.is_default = default_hint.map(|def| {
                def.eq_ignore_ascii_case(chosen) || def.eq_ignore_ascii_case(trimmed_key)
            });

            Some(choice)
        }
        Value::Object(nested) => {
            let raw = parse_map_ref::<RawEffortObject>(nested)?;
            if raw.supported != Some(true) {
                return None;
            }
            Some(raw.into_choice(trimmed_key.to_string(), default_hint))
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

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawChatCapability {
    #[serde(deserialize_with = "lenient_bool")]
    chat: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct RawModelEntry {
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) id: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) model: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) value: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) name: Option<String>,
    #[serde(alias = "display_name", deserialize_with = "non_empty_trimmed")]
    pub(crate) display_name: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) description: Option<String>,
    #[serde(alias = "is_default", deserialize_with = "lenient_opt_bool")]
    pub(crate) is_default: Option<bool>,
    #[serde(deserialize_with = "lenient_opt_bool")]
    pub(crate) is_recommended: Option<bool>,
    #[serde(deserialize_with = "lenient_bool")]
    pub(crate) is_internal: bool,
    #[serde(deserialize_with = "lenient_bool")]
    pub(crate) hidden: bool,
    #[serde(rename = "type", deserialize_with = "non_empty_trimmed")]
    pub(crate) model_type: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) mode: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    capabilities: RawChatCapability,
    #[serde(deserialize_with = "default_on_error")]
    supported_generation_methods: Option<Vec<Value>>,
}

impl RawModelEntry {
    pub(crate) fn display_name_or_name(&self, fallback_slug: &str) -> String {
        self.display_name
            .clone()
            .or_else(|| self.name.clone())
            .unwrap_or_else(|| fallback_slug.to_string())
    }

    pub(crate) fn supports_gemini_generate_content(&self) -> bool {
        match self.supported_generation_methods.as_deref() {
            Some(methods) if !methods.is_empty() => methods.iter().any(|method| {
                method
                    .as_str()
                    .is_some_and(|val| val.eq_ignore_ascii_case("generateContent"))
            }),
            _ => true,
        }
    }

    /// Filters out obvious non-chat utility models (embeddings, speech, image, moderation, rerank)
    /// returned by generic OpenAI-compatible `/models` endpoints.
    pub(crate) fn is_non_chat_openai(&self, slug: &str) -> bool {
        if self.hidden {
            return true;
        }

        if let Some(model_type) = self.model_type.as_deref().or(self.mode.as_deref()) {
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

        if self.capabilities.chat {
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

    pub(crate) fn into_discovered(
        self,
        slug: String,
        name: String,
        raw_obj: &Map<String, Value>,
    ) -> DiscoveredProviderModel {
        let is_default = self.is_default.or(self.is_recommended).filter(|&flag| flag);

        DiscoveredProviderModel {
            slug,
            name,
            description: self.description,
            is_default,
            options: extract_strict_thought_options(raw_obj),
        }
    }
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

/// Builds candidate model-listing URLs for versioned REST endpoints (OpenAI, Anthropic, Gemini).
///
/// When `base` already ends with `/models`, returns `[base]`; when it ends with a version segment
/// (such as `/v1` or `/v4`), returns `[{base}/models]`; otherwise tries
/// `{base}/{default_version}/models` first with `{base}/models` as a 404 fallback.
pub(crate) fn build_versioned_models_urls(base: &Url, default_version: &str) -> Vec<Url> {
    match last_non_empty_path_segment(base) {
        Some(seg) if seg.eq_ignore_ascii_case("models") => vec![base.clone()],
        Some(seg) if is_version_segment(seg) => vec![append_path_segments(base, &["models"])],
        _ => vec![
            append_path_segments(base, &[default_version, "models"]),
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
