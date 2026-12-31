//! Shared pre-start option resolution and startup option reconciliation for `ActiveChat` sessions.
//!
//! Used by both the desktop `AppRuntime` and `RemoteHostService` so newly created and resumed
//! sessions consistently apply persisted per-chat choices (`last_mode_id`, `last_model_id`,
//! `last_thought_level`) and Provider Settings defaults (`default_mode`, `default_model`,
//! `default_thought_level`).

use std::sync::Arc;

use nmd_agent_core::harness::HarnessRegistry;
use nmd_base::id::ChatId;
use nmd_protocol::chat::ChatConfigOption;
use nmd_storage::Database;
use nmd_storage::provider::ProviderConfig;
use tracing::{debug, warn};

use crate::active_chat::ActiveChat;
use crate::error::ChatError;
use crate::provider_ops::{resolve_provider_default_mode_with_ops, resolve_provider_thought_level};
use crate::runtime::ChatRuntime;

/// Saved per-chat configuration values read from SQLite before starting or resuming a session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreStartChatOptions {
    pub saved_mode: Option<String>,
    pub saved_model: Option<String>,
    pub saved_thought_level: Option<String>,
}

/// Origin of an automatically resolved startup model target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupModelSource {
    /// Historical `last_model_id` persisted on a resumed chat (best-effort; old models may be retired).
    SavedChat,
    /// Configured `provider.models.default_model` from Provider Settings.
    ProviderDefault,
}

/// Finds a config option by case-insensitive `id` or `category`.
pub fn find_config_option<'a>(
    options: &'a [ChatConfigOption],
    key: &str,
) -> Option<&'a ChatConfigOption> {
    options.iter().find(|opt| {
        opt.id.eq_ignore_ascii_case(key)
            || opt
                .category
                .as_deref()
                .is_some_and(|cat| cat.eq_ignore_ascii_case(key))
    })
}

/// Returns the trimmed non-empty `current_value` of the config option matching `key`.
pub fn find_config_option_value(options: &[ChatConfigOption], key: &str) -> Option<String> {
    find_config_option(options, key)
        .map(|opt| opt.current_value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Loads persisted `last_mode_id`, `last_model_id`, and `last_thought_level` for `chat_id`.
pub async fn load_prestart_chat_options(db: &Database, chat_id: &ChatId) -> PreStartChatOptions {
    let chat_id = chat_id.clone();

    let Some(record) = db
        .read(move |db| db.get_chat(&chat_id))
        .await
        .ok()
        .flatten()
    else {
        return PreStartChatOptions::default();
    };

    let clean = |val: Option<String>| {
        val.and_then(|raw| {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
    };

    PreStartChatOptions {
        saved_mode: clean(record.last_mode_id),
        saved_model: clean(record.last_model_id),
        saved_thought_level: clean(record.last_thought_level),
    }
}

/// Resolves the desired permission/mode target from persisted chat state or provider defaults.
pub fn resolve_startup_mode_target(
    harnesses: &HarnessRegistry,
    provider: &ProviderConfig,
    pre_start: &PreStartChatOptions,
    live_options: &[ChatConfigOption],
) -> Option<String> {
    let config_ops = harnesses.get(provider.ty())?.config_ops();

    let desired = pre_start
        .saved_mode
        .as_deref()
        .and_then(|raw| config_ops.normalize_mode_id(raw))
        .or_else(|| resolve_provider_default_mode_with_ops(provider, config_ops))?;

    if desired == "full-access" {
        return Some(desired);
    }

    if let Some(mode_opt) = find_config_option(live_options, "mode")
        && !mode_opt.options.is_empty()
        && !mode_opt
            .options
            .iter()
            .any(|choice| choice.value == desired)
    {
        return None;
    }

    Some(desired)
}

/// Resolves the desired model target and its origin from persisted chat state or provider defaults.
pub fn resolve_startup_model_target_with_source(
    harnesses: &HarnessRegistry,
    provider: &ProviderConfig,
    pre_start: &PreStartChatOptions,
    live_options: &[ChatConfigOption],
) -> Option<(String, StartupModelSource)> {
    let live_model_opt = find_config_option(live_options, "model");
    let config_ops = harnesses.get(provider.ty()).map(|h| h.config_ops());

    let custom_models = provider
        .models
        .as_ref()
        .map(|s| s.custom_models.as_slice())
        .unwrap_or(&[]);

    let is_allowed = |candidate: &str| -> bool {
        let Some(model_opt) = live_model_opt else {
            return true;
        };

        model_opt.options.is_empty()
            || model_opt
                .options
                .iter()
                .any(|choice| choice.value == candidate)
            || custom_models
                .iter()
                .any(|custom| custom.slug.trim() == candidate)
    };

    if let Some(saved) = pre_start.saved_model.as_deref() {
        if let Some(model_opt) = live_model_opt
            && !model_opt.options.is_empty()
            && let Some(ops) = config_ops
            && let Some(matched) = ops.match_saved_model_slug(saved, &model_opt.options)
        {
            return Some((matched.to_string(), StartupModelSource::SavedChat));
        }

        if is_allowed(saved) {
            return Some((saved.to_string(), StartupModelSource::SavedChat));
        }
    }

    let configured_default = provider
        .models
        .as_ref()
        .and_then(|s| s.default_model.as_deref())
        .map(str::trim)
        .filter(|val| !val.is_empty())?;

    is_allowed(configured_default).then(|| {
        (
            configured_default.to_string(),
            StartupModelSource::ProviderDefault,
        )
    })
}

/// Pushes the persisted or provider-default thought level onto a live `ActiveChat`.
pub async fn apply_configured_default_thought_level(
    harnesses: &HarnessRegistry,
    active: &Arc<ActiveChat>,
    provider: &ProviderConfig,
    saved_thought_level: Option<&str>,
) {
    let live_options = active.config_options();

    let Some((thought_id, desired_effort, current_value)) = resolve_provider_thought_level(
        &live_options,
        provider.models.as_ref(),
        saved_thought_level,
    ) else {
        return;
    };

    let force_sync = harnesses
        .get(provider.ty())
        .is_some_and(|h| h.capabilities().requires_startup_thought_level_sync);

    if !force_sync && current_value == desired_effort {
        return;
    }

    if let Err(err) = active
        .set_config_option_with_options(thought_id.clone(), desired_effort.clone(), false, false)
        .await
    {
        warn!(
            config_id = thought_id.as_str(),
            effort = desired_effort.as_str(),
            error = %err,
            "failed to apply configured default thought level"
        );
    }
}

impl ChatRuntime {
    /// Applies persisted per-chat options or provider defaults (`mode`, `model`, `thought_level`)
    /// onto a freshly created or resumed live `ActiveChat`.
    pub async fn apply_startup_chat_options(
        &self,
        active: &Arc<ActiveChat>,
        provider: &ProviderConfig,
        pre_start: &PreStartChatOptions,
    ) -> Result<(), ChatError> {
        let harnesses = self.harnesses();
        let chat_id = active.chat_id();
        let live_options = active.config_options();

        if let Some(target_mode) =
            resolve_startup_mode_target(harnesses, provider, pre_start, &live_options)
        {
            let already_matches = find_config_option(&live_options, "mode")
                .is_some_and(|opt| opt.current_value == target_mode);

            if !already_matches && let Err(err) = active.set_mode(target_mode.clone()).await {
                warn!(
                    chat_id = chat_id.as_str(),
                    mode_id = target_mode.as_str(),
                    error = %err,
                    "failed to apply startup mode"
                );
            }
        }

        let live_options = active.config_options();

        if let Some((target_model, source)) =
            resolve_startup_model_target_with_source(harnesses, provider, pre_start, &live_options)
        {
            let matched = find_config_option(&live_options, "model");
            let target_id = matched
                .map(|opt| opt.id.clone())
                .unwrap_or_else(|| "model".to_string());
            let already_matches = matched.is_some_and(|opt| opt.current_value == target_model);

            if !already_matches {
                debug!(
                    chat_id = chat_id.as_str(),
                    provider_id = provider.id.as_str(),
                    target_model = target_model.as_str(),
                    ?source,
                    "applying startup model option"
                );

                if let Err(err) = active
                    .set_config_option_with_options(target_id, target_model.clone(), false, false)
                    .await
                {
                    warn!(
                        chat_id = chat_id.as_str(),
                        model = target_model.as_str(),
                        ?source,
                        error = %err,
                        "failed to apply startup model"
                    );

                    if source == StartupModelSource::ProviderDefault {
                        return Err(err);
                    }
                }
            }
        }

        apply_configured_default_thought_level(
            harnesses,
            active,
            provider,
            pre_start.saved_thought_level.as_deref(),
        )
        .await;

        Ok(())
    }
}
