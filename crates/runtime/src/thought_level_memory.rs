use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;

use nmd_protocol::chat::ChatConfigOption;
use nmd_protocol::id::ProviderId;
use nmd_protocol::provider::{ModelThoughtLevelsPolicy, ProviderModelSettings};
use parking_lot::Mutex;

const MAX_RUNTIME_STICKY_ENTRIES: usize = 256;
const MAX_SESSION_STICKY_ENTRIES: usize = 128;

/// Returns whether a config option ID denotes a reasoning / thinking effort selector across
/// ACP, Claude, Codex, and DeepSeek Harness adapters.
pub fn is_thought_level_option_id(id: &str) -> bool {
    let trimmed = id.trim();

    trimmed.eq_ignore_ascii_case("thought_level")
        || trimmed.eq_ignore_ascii_case("reasoning_effort")
        || trimmed.eq_ignore_ascii_case("effort")
}

/// Returns whether a `ChatConfigOption` represents the reasoning / thinking effort selector.
pub fn is_thought_level_option(opt: &ChatConfigOption) -> bool {
    is_thought_level_option_id(&opt.id)
        || opt
            .category
            .as_deref()
            .is_some_and(|cat| cat.eq_ignore_ascii_case("thought_level"))
}

/// Bounded LRU in-memory map storing the last manually chosen thinking intensity per
/// `(provider_id, model_slug)` across chats within the running process. Entries are evicted
/// when provider model settings change so explicit settings updates take effect immediately.
#[derive(Debug, Default)]
pub struct ModelThoughtLevelMemory {
    entries: VecDeque<((ProviderId, String), String)>,
}

impl ModelThoughtLevelMemory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Looks up the sticky thought level for `(provider_id, model_slug)` and refreshes its LRU recency.
    pub fn get(&mut self, provider_id: &ProviderId, model_slug: &str) -> Option<String> {
        let clean_model = model_slug.trim();

        if provider_id.as_str().is_empty() || clean_model.is_empty() {
            return None;
        }

        let pos = self
            .entries
            .iter()
            .position(|((pid, slug), _)| pid == provider_id && slug == clean_model)?;

        let entry = self.entries.remove(pos)?;
        let value = entry.1.clone();

        self.entries.push_back(entry);

        Some(value)
    }

    /// Reads the sticky thought level without mutating LRU order (suitable for UI render paths).
    pub fn peek(&self, provider_id: &ProviderId, model_slug: &str) -> Option<String> {
        let clean_model = model_slug.trim();

        if provider_id.as_str().is_empty() || clean_model.is_empty() {
            return None;
        }

        self.entries
            .iter()
            .find(|((pid, slug), _)| pid == provider_id && slug == clean_model)
            .map(|(_, value)| value.clone())
    }

    /// Records a manual thinking intensity selection for `(provider_id, model_slug)`.
    pub fn set(&mut self, provider_id: &ProviderId, model_slug: &str, thought_level: &str) {
        let clean_model = model_slug.trim();
        let clean_level = thought_level.trim();

        if provider_id.as_str().is_empty() || clean_model.is_empty() || clean_level.is_empty() {
            return;
        }

        if let Some(pos) = self
            .entries
            .iter()
            .position(|((pid, slug), _)| pid == provider_id && slug == clean_model)
        {
            self.entries.remove(pos);
        } else if self.entries.len() >= MAX_RUNTIME_STICKY_ENTRIES {
            self.entries.pop_front();
        }

        self.entries.push_back((
            (provider_id.clone(), clean_model.to_string()),
            clean_level.to_string(),
        ));
    }

    pub fn clear_for_model(&mut self, provider_id: &ProviderId, model_slug: &str) {
        let clean_model = model_slug.trim();

        if provider_id.as_str().is_empty() || clean_model.is_empty() {
            return;
        }

        self.entries
            .retain(|((pid, slug), _)| !(pid == provider_id && slug == clean_model));
    }

    pub fn clear_for_provider(&mut self, provider_id: &ProviderId) {
        if provider_id.as_str().is_empty() {
            return;
        }

        self.entries.retain(|((pid, _), _)| pid != provider_id);
    }

    pub fn clear_all(&mut self) {
        self.entries.clear();
    }
}

/// Per-chat sticky thinking intensity tracker backed by an optional runtime-wide
/// `ModelThoughtLevelMemory`. Distinguishes session-seeded values (kept local to the chat)
/// from explicit manual user choices (which also update cross-chat sticky memory).
#[derive(Debug)]
pub struct SessionThoughtLevelTracker {
    provider_id: ProviderId,
    runtime_memory: Option<Arc<Mutex<ModelThoughtLevelMemory>>>,
    session_sticky: VecDeque<(String, String)>,
}

impl SessionThoughtLevelTracker {
    pub fn new(
        provider_id: ProviderId,
        runtime_memory: Option<Arc<Mutex<ModelThoughtLevelMemory>>>,
    ) -> Self {
        Self {
            provider_id,
            runtime_memory,
            session_sticky: VecDeque::new(),
        }
    }

    /// Seeds the chat-local sticky map only when `model_slug` has no entry yet so initial
    /// session defaults can be restored when switching back within the same chat without
    /// polluting cross-chat memory.
    pub fn seed_if_absent(&mut self, model_slug: Option<&str>, thought_level: Option<&str>) {
        let Some(clean_model) = model_slug.map(str::trim).filter(|val| !val.is_empty()) else {
            return;
        };

        let Some(clean_level) = thought_level.map(str::trim).filter(|val| !val.is_empty()) else {
            return;
        };

        if self
            .session_sticky
            .iter()
            .any(|(slug, _)| slug == clean_model)
        {
            return;
        }

        self.set_session_entry(clean_model, clean_level);
    }

    /// Records an explicit manual thought-level choice in both chat-local and runtime-wide memory.
    pub fn record_manual_selection(
        &mut self,
        model_slug: Option<&str>,
        thought_level: Option<&str>,
    ) {
        let Some(clean_model) = model_slug.map(str::trim).filter(|val| !val.is_empty()) else {
            return;
        };

        let Some(clean_level) = thought_level.map(str::trim).filter(|val| !val.is_empty()) else {
            return;
        };

        self.set_session_entry(clean_model, clean_level);

        if let Some(memory) = &self.runtime_memory {
            memory
                .lock()
                .set(&self.provider_id, clean_model, clean_level);
        }
    }

    /// Returns the preferred sticky thought level for `model_slug`, checking chat-local memory
    /// before falling back to cross-chat runtime memory.
    pub fn get_sticky(&mut self, model_slug: Option<&str>) -> Option<String> {
        let clean_model = model_slug.map(str::trim).filter(|val| !val.is_empty())?;

        if let Some(pos) = self
            .session_sticky
            .iter()
            .position(|(slug, _)| slug == clean_model)
            && let Some(entry) = self.session_sticky.remove(pos)
        {
            let value = entry.1.clone();

            self.session_sticky.push_back(entry);

            return Some(value);
        }

        self.runtime_memory
            .as_ref()
            .and_then(|memory| memory.lock().get(&self.provider_id, clean_model))
    }

    pub fn clear_for_model(&mut self, model_slug: &str) {
        let clean_model = model_slug.trim();

        if clean_model.is_empty() {
            return;
        }

        self.session_sticky.retain(|(slug, _)| slug != clean_model);
    }

    pub fn clear_all_session_sticky(&mut self) {
        self.session_sticky.clear();
    }

    fn set_session_entry(&mut self, model_slug: &str, thought_level: &str) {
        if let Some(pos) = self
            .session_sticky
            .iter()
            .position(|(slug, _)| slug == model_slug)
        {
            self.session_sticky.remove(pos);
        } else if self.session_sticky.len() >= MAX_SESSION_STICKY_ENTRIES {
            self.session_sticky.pop_front();
        }

        self.session_sticky
            .push_back((model_slug.to_string(), thought_level.to_string()));
    }
}

/// Resolves the thinking intensity to apply when switching models mid-session or pre-start.
///
/// Precedence:
/// `sticky_thought_level > spec.default_level > settings.default_thought_level > custom_default > native_default`.
/// Returns `None` when the target model policy is `ModelThoughtLevelsPolicy::Disabled`.
/// When `supported_values` is `Some`, candidates not present in that slice are skipped.
pub fn resolve_model_switch_thought_level(
    model_slug: Option<&str>,
    settings: Option<&ProviderModelSettings>,
    sticky_thought_level: Option<&str>,
    custom_default: Option<&str>,
    native_default: Option<&str>,
    supported_values: Option<&[String]>,
) -> Option<String> {
    let clean_slug = model_slug.map(str::trim).filter(|val| !val.is_empty());

    let spec = clean_slug.and_then(|slug| settings?.thought_level_spec(slug));

    if let Some(model_spec) = spec
        && model_spec.supported == ModelThoughtLevelsPolicy::Disabled
    {
        return None;
    }

    let per_model = spec.and_then(|model_spec| model_spec.default_level.as_deref());
    let provider_default = settings.and_then(|s| s.default_thought_level.as_deref());

    pick_first_valid_thought_level(
        [
            sticky_thought_level,
            per_model,
            provider_default,
            custom_default,
            native_default,
        ],
        supported_values,
    )
}

fn pick_first_valid_thought_level<const N: usize>(
    candidates: [Option<&str>; N],
    supported_values: Option<&[String]>,
) -> Option<String> {
    for raw in candidates {
        let Some(trimmed) = raw.map(str::trim).filter(|val| !val.is_empty()) else {
            continue;
        };

        if let Some(allowed) = supported_values
            && !allowed.iter().any(|choice| choice == trimmed)
        {
            continue;
        }

        return Some(trimmed.to_string());
    }

    None
}

/// Collects every model slug whose per-model `ModelThoughtLevelSpec` was added, changed,
/// or removed between `previous` and `next`.
pub fn collect_changed_model_thought_level_slugs(
    previous: Option<&ProviderModelSettings>,
    next: Option<&ProviderModelSettings>,
) -> Vec<String> {
    let prev_map = previous.map(|s| &s.model_thought_specs);
    let next_map = next.map(|s| &s.model_thought_specs);

    let mut changed = BTreeSet::new();

    if let Some(prev) = prev_map {
        for (slug, val) in prev {
            if next_map.and_then(|map| map.get(slug)) != Some(val) {
                changed.insert(slug.clone());
            }
        }
    }

    if let Some(next) = next_map {
        for (slug, val) in next {
            if prev_map.and_then(|map| map.get(slug)) != Some(val) {
                changed.insert(slug.clone());
            }
        }
    }

    changed.into_iter().collect()
}

/// Returns whether a provider settings update changed the provider-wide `default_thought_level`.
pub fn did_provider_default_thought_level_change(
    previous: Option<&ProviderModelSettings>,
    next: Option<&ProviderModelSettings>,
) -> bool {
    let prev_val = previous
        .and_then(|s| s.default_thought_level.as_deref())
        .map(str::trim)
        .filter(|val| !val.is_empty());

    let next_val = next
        .and_then(|s| s.default_thought_level.as_deref())
        .map(str::trim)
        .filter(|val| !val.is_empty());

    prev_val != next_val
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn runtime_memory_enforces_lru_eviction_and_scoping() {
        let mut memory = ModelThoughtLevelMemory::new();

        let p_a = ProviderId::from("claude");
        let p_b = ProviderId::from("codex");

        memory.set(&p_a, "claude-opus", "max");
        memory.set(&p_b, "gpt-5.4", "high");

        assert_eq!(memory.get(&p_a, "claude-opus").as_deref(), Some("max"));
        assert_eq!(memory.peek(&p_b, "gpt-5.4").as_deref(), Some("high"));

        memory.clear_for_model(&p_a, "claude-opus");

        assert_eq!(memory.get(&p_a, "claude-opus"), None);
        assert_eq!(memory.get(&p_b, "gpt-5.4").as_deref(), Some("high"));

        memory.clear_for_provider(&p_b);

        assert_eq!(memory.get(&p_b, "gpt-5.4"), None);

        // Fill beyond capacity and verify the oldest untouched entry is evicted.
        for i in 0..MAX_RUNTIME_STICKY_ENTRIES {
            memory.set(&p_a, &format!("model-{i}"), "low");
        }

        // Touch model-0 so model-1 becomes the LRU victim.
        assert_eq!(memory.get(&p_a, "model-0").as_deref(), Some("low"));

        memory.set(&p_a, "model-new", "high");

        assert_eq!(memory.peek(&p_a, "model-0").as_deref(), Some("low"));
        assert_eq!(memory.peek(&p_a, "model-1"), None);
        assert_eq!(memory.peek(&p_a, "model-new").as_deref(), Some("high"));
    }

    #[test]
    fn session_tracker_isolates_seeded_defaults_from_cross_chat_memory() {
        let shared = Arc::new(Mutex::new(ModelThoughtLevelMemory::new()));
        let provider_id = ProviderId::from("claude");

        let mut session_a =
            SessionThoughtLevelTracker::new(provider_id.clone(), Some(Arc::clone(&shared)));

        let mut session_b =
            SessionThoughtLevelTracker::new(provider_id.clone(), Some(Arc::clone(&shared)));

        // Seeding in session A stays local to session A.
        session_a.seed_if_absent(Some("claude-sonnet"), Some("medium"));

        assert_eq!(
            session_a.get_sticky(Some("claude-sonnet")).as_deref(),
            Some("medium")
        );
        assert_eq!(session_b.get_sticky(Some("claude-sonnet")), None);

        // Manual choice in session A propagates to session B via shared runtime memory.
        session_a.record_manual_selection(Some("claude-opus"), Some("max"));

        assert_eq!(
            session_b.get_sticky(Some("claude-opus")).as_deref(),
            Some("max")
        );

        // Session-local entry in session B overrides cross-chat runtime memory.
        session_b.seed_if_absent(Some("claude-opus"), Some("low"));

        assert_eq!(
            session_b.get_sticky(Some("claude-opus")).as_deref(),
            Some("low")
        );
    }

    #[test]
    fn resolve_model_switch_respects_precedence_and_supported_values() {
        use nmd_protocol::provider::ModelThoughtLevelSpec;

        let mut per_model = BTreeMap::new();

        per_model.insert(
            "model-a".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Inherit,
                default_level: Some("high".to_string()),
            },
        );

        per_model.insert(
            "model-disabled".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Disabled,
                default_level: Some("high".to_string()),
            },
        );

        let settings = ProviderModelSettings {
            default_thought_level: Some("medium".to_string()),
            model_thought_specs: per_model,
            ..ProviderModelSettings::default()
        };

        let allowed = vec!["low".to_string(), "medium".to_string(), "high".to_string()];

        // Sticky wins if valid; falls through to per-model if unsupported by target model.
        assert_eq!(
            resolve_model_switch_thought_level(
                Some("model-a"),
                Some(&settings),
                Some("low"),
                Some("medium"),
                None,
                Some(&allowed),
            )
            .as_deref(),
            Some("low")
        );

        assert_eq!(
            resolve_model_switch_thought_level(
                Some("model-a"),
                Some(&settings),
                Some("max"),
                None,
                None,
                Some(&allowed),
            )
            .as_deref(),
            Some("high")
        );

        // Disabled policy skips thought-level sync completely.
        assert_eq!(
            resolve_model_switch_thought_level(
                Some("model-disabled"),
                Some(&settings),
                Some("low"),
                None,
                Some("medium"),
                Some(&allowed),
            ),
            None
        );

        // Without per-model override, falls through to provider default.
        assert_eq!(
            resolve_model_switch_thought_level(
                Some("model-b"),
                Some(&settings),
                None,
                None,
                Some("low"),
                Some(&allowed),
            )
            .as_deref(),
            Some("medium")
        );
    }

    #[test]
    fn collects_changed_per_model_thought_level_slugs() {
        use nmd_protocol::provider::{ModelThoughtLevelSpec, ThoughtLevelOption};

        let mut prev_map = BTreeMap::new();

        prev_map.insert(
            "a".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Inherit,
                default_level: Some("low".to_string()),
            },
        );

        prev_map.insert(
            "b".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Inherit,
                default_level: Some("high".to_string()),
            },
        );

        let mut next_map = BTreeMap::new();

        next_map.insert(
            "a".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Inherit,
                default_level: Some("low".to_string()),
            },
        );

        next_map.insert(
            "b".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Custom {
                    levels: vec![ThoughtLevelOption {
                        value: "xhigh".to_string(),
                        label: None,
                        description: None,
                    }],
                },
                default_level: Some("high".to_string()),
            },
        );

        next_map.insert(
            "c".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Disabled,
                default_level: None,
            },
        );

        let prev = ProviderModelSettings {
            model_thought_specs: prev_map,
            ..ProviderModelSettings::default()
        };

        let next = ProviderModelSettings {
            model_thought_specs: next_map,
            ..ProviderModelSettings::default()
        };

        assert_eq!(
            collect_changed_model_thought_level_slugs(Some(&prev), Some(&next)),
            vec!["b".to_string(), "c".to_string()]
        );
    }
}
