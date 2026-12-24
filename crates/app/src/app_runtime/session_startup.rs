//! Pre-start option resolution and live agent session startup / resume coordination.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::provider_ops::{
    PendingChatOptions, normalize_provider_mode_id, resolve_provider_default_mode,
    resolve_saved_model_choice, sanitize_endpoint_for_log,
};
use nmd_chat::runtime::{ChatRuntime, ResumeChatRequest};
use nmd_protocol::chat::{ChatConfigOption, is_thought_level_option_id};
use nmd_protocol::provider::ProviderType;
use nmd_storage::Database;
use nmd_storage::provider::{ModelThoughtLevelsPolicy, ProviderConfig};
use parking_lot::Mutex;
use tracing::{debug, warn};

use super::{PromptActionError, ProviderOptionTemplateCache};

#[derive(Clone, Debug, Default)]
pub(super) struct PreStartChatOptions {
    pub(super) saved_mode: Option<String>,
    pub(super) saved_model: Option<String>,
    pub(super) saved_thought_level: Option<String>,
}

pub(super) async fn load_prestart_chat_options(
    db: &Database,
    chat_id: &ChatId,
) -> PreStartChatOptions {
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

pub(super) fn resolve_startup_mode_target(
    provider: &ProviderConfig,
    pre_start: &PreStartChatOptions,
    live_options: &[ChatConfigOption],
) -> Option<String> {
    let provider_kind = provider.ty();

    let desired = pre_start
        .saved_mode
        .as_deref()
        .and_then(|raw| normalize_provider_mode_id(provider_kind, raw))
        .or_else(|| resolve_provider_default_mode(provider))?;

    if desired == "full-access" {
        return Some(desired);
    }

    let live_mode_opt = live_options.iter().find(|opt| {
        opt.id.eq_ignore_ascii_case("mode")
            || opt
                .category
                .as_deref()
                .is_some_and(|cat| cat.eq_ignore_ascii_case("mode"))
    });

    if let Some(mode_opt) = live_mode_opt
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StartupModelSource {
    /// Historical `last_model_id` persisted on a resumed chat (best-effort; old models may be retired).
    SavedChat,
    /// Explicit `provider.models.default_model` configured in Provider Settings.
    ProviderDefault,
}

#[cfg(test)]
pub(super) fn resolve_startup_model_target(
    provider: &ProviderConfig,
    pre_start: &PreStartChatOptions,
    live_options: &[ChatConfigOption],
) -> Option<String> {
    resolve_startup_model_target_with_source(provider, pre_start, live_options)
        .map(|(model, _)| model)
}

pub(super) fn resolve_startup_model_target_with_source(
    provider: &ProviderConfig,
    pre_start: &PreStartChatOptions,
    live_options: &[ChatConfigOption],
) -> Option<(String, StartupModelSource)> {
    let live_model_opt = live_options.iter().find(|opt| {
        opt.id.eq_ignore_ascii_case("model")
            || opt
                .category
                .as_deref()
                .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
    });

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
            && let Some(matched) =
                resolve_saved_model_choice(provider.ty(), saved, &model_opt.options)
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

pub(super) fn store_provider_option_template(
    cache: &ProviderOptionTemplateCache,
    provider_id: &ProviderId,
    options: &[ChatConfigOption],
) {
    if options.is_empty() {
        return;
    }

    let existing = cache.lock().get(provider_id).cloned();

    if existing.as_deref() == Some(options) {
        return;
    }

    let next: Arc<[ChatConfigOption]> = Arc::from(options.to_vec());
    let previous = cache.lock().insert(provider_id.clone(), next);

    drop(previous);
}

pub(super) fn store_provider_option_template_owned(
    cache: &ProviderOptionTemplateCache,
    provider_id: &ProviderId,
    options: Vec<ChatConfigOption>,
) {
    if options.is_empty() {
        return;
    }

    let existing = cache.lock().get(provider_id).cloned();

    if existing.as_deref() == Some(options.as_slice()) {
        return;
    }

    let next: Arc<[ChatConfigOption]> = Arc::from(options);
    let previous = cache.lock().insert(provider_id.clone(), next);

    drop(previous);
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn start_or_reconnect_chat(
    runtime: &Arc<ChatRuntime>,
    db: &Database,
    pending_options_map: &Mutex<HashMap<ChatId, PendingChatOptions>>,
    template_cache: &ProviderOptionTemplateCache,
    chat_id: &ChatId,
    workspace_id: &WorkspaceId,
    provider: &ProviderConfig,
    force_reconnect: bool,
) -> Result<Arc<ActiveChat>, PromptActionError> {
    let _ = db.flush().await;

    let pre_start = load_prestart_chat_options(db, chat_id).await;

    let queued_snapshot: Vec<(String, String)> = pending_options_map
        .lock()
        .get(chat_id)
        .map(PendingChatOptions::ordered_config_options)
        .unwrap_or_default();

    let custom_models: Vec<&str> = provider
        .models
        .as_ref()
        .map(|m| m.custom_models.iter().map(|c| c.slug.as_str()).collect())
        .unwrap_or_default();

    debug!(
        chat_id = chat_id.as_str(),
        provider_id = provider.id.as_str(),
        provider_kind = provider.ty().as_str(),
        force_reconnect,
        custom_api_endpoint = %sanitize_endpoint_for_log(provider.options.custom_api_endpoint()),
        custom_api_key_redacted = provider
            .options
            .custom_api()
            .is_some_and(|api| api.is_redacted()),
        default_model = ?provider.models.as_ref().and_then(|m| m.default_model.as_deref()),
        custom_models = ?custom_models,
        pre_start_saved_model = ?pre_start.saved_model,
        pre_start_saved_mode = ?pre_start.saved_mode,
        queued_config_options = ?queued_snapshot,
        "starting or reconnecting chat session"
    );

    let mcp_servers = runtime
        .effective_mcp_servers(workspace_id)
        .await
        .unwrap_or_default();

    let request = ResumeChatRequest {
        chat_id: chat_id.clone(),
        provider: provider.clone(),
        mcp_servers,
        allow_html_file_read: false,
        bot_context: None,
    };

    let started = if force_reconnect {
        runtime.reconnect_chat(request).await
    } else {
        runtime.resume_chat(request).await
    }
    .map_err(|err| {
        warn!(
            chat_id = chat_id.as_str(),
            workspace_id = workspace_id.as_str(),
            provider_id = provider.id.as_str(),
            provider_kind = provider.ty().as_str(),
            force_reconnect,
            error = %err,
            "failed to start or reconnect chat session"
        );

        PromptActionError::from_chat_error(err)
    })?;

    let initial_options = started.config_options();

    let initial_model_opt = initial_options.iter().find(|opt| {
        opt.id.eq_ignore_ascii_case("model")
            || opt
                .category
                .as_deref()
                .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
    });

    let initial_model_choices: Vec<&str> = initial_model_opt
        .map(|opt| opt.options.iter().map(|c| c.value.as_str()).collect())
        .unwrap_or_default();

    debug!(
        chat_id = chat_id.as_str(),
        provider_id = provider.id.as_str(),
        live_model_current = ?initial_model_opt.map(|opt| opt.current_value.as_str()),
        live_model_choices = ?initial_model_choices,
        "chat session live before pending option flush"
    );

    let flush_result = flush_pending_options_after_start(
        &started,
        chat_id,
        provider,
        &pre_start,
        true,
        pending_options_map,
    )
    .await;

    started
        .record_local_external_write_and_followup(false)
        .await;

    let final_options = started.config_options();

    let final_model_current = final_options
        .iter()
        .find(|opt| {
            opt.id.eq_ignore_ascii_case("model")
                || opt
                    .category
                    .as_deref()
                    .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
        })
        .map(|opt| opt.current_value.as_str());

    debug!(
        chat_id = chat_id.as_str(),
        provider_id = provider.id.as_str(),
        final_model_current = ?final_model_current,
        "chat session ready after pending option flush"
    );

    store_provider_option_template_owned(template_cache, &provider.id, final_options);

    flush_result?;

    Ok(started)
}

pub(super) async fn flush_pending_options_after_start(
    active: &Arc<ActiveChat>,
    chat_id: &ChatId,
    provider: &ProviderConfig,
    pre_start: &PreStartChatOptions,
    reconcile_defaults: bool,
    pending_options_map: &Mutex<HashMap<ChatId, PendingChatOptions>>,
) -> Result<(), PromptActionError> {
    let mut applied_defaults = !reconcile_defaults;
    let mut applied_default_thought = !reconcile_defaults;

    for _pass in 0..4 {
        let mut pending = pending_options_map
            .lock()
            .remove(chat_id)
            .unwrap_or_default();

        let mut auto_injected_model_source: Option<StartupModelSource> = None;

        let is_startup_reconcile_pass = !applied_defaults;

        if !applied_defaults {
            applied_defaults = true;

            let live_options = active.config_options();

            if pending.mode.is_none()
                && let Some(target_mode) =
                    resolve_startup_mode_target(provider, pre_start, &live_options)
            {
                pending.set_mode(target_mode);
            }

            let has_queued_model = pending
                .config_options
                .iter()
                .any(|(id, _)| id.eq_ignore_ascii_case("model"));

            if !has_queued_model {
                let resolved_target =
                    resolve_startup_model_target_with_source(provider, pre_start, &live_options);

                debug!(
                    chat_id = chat_id.as_str(),
                    provider_id = provider.id.as_str(),
                    saved_model = ?pre_start.saved_model,
                    configured_default_model = ?provider.models.as_ref().and_then(|m| m.default_model.as_deref()),
                    resolved_startup_model = ?resolved_target,
                    "resolved startup default model target"
                );

                if let Some((target_model, source)) = resolved_target {
                    pending.set_startup_model_if_absent(target_model);

                    auto_injected_model_source = Some(source);
                }
            }
        }

        if pending.is_empty() && applied_defaults {
            if !applied_default_thought {
                apply_configured_default_thought_level(
                    active,
                    provider,
                    pre_start.saved_thought_level.as_deref(),
                )
                .await;
            }

            break;
        }

        if let Some(mode_id) = pending.mode.take() {
            let live_options = active.config_options();

            let already_matches = live_options.iter().any(|opt| {
                (opt.id.eq_ignore_ascii_case("mode")
                    || opt
                        .category
                        .as_deref()
                        .is_some_and(|cat| cat.eq_ignore_ascii_case("mode")))
                    && opt.current_value == mode_id
            });

            if !already_matches && let Err(err) = active.set_mode(mode_id.clone()).await {
                warn!(
                    chat_id = chat_id.as_str(),
                    mode_id = mode_id.as_str(),
                    error = %err,
                    "failed to apply queued pre-start mode"
                );
            }
        }

        let ordered_configs = pending.ordered_config_options();
        let live_options_before = active.config_options();

        let mut had_explicit_thought = ordered_configs.iter().any(|(id, _)| {
            is_thought_level_option_id(id)
                || live_options_before
                    .iter()
                    .any(|opt| opt.id.eq_ignore_ascii_case(id) && opt.is_thought_level())
        });

        let mut synced_thought_during_model_switch = false;

        for (config_id, value) in ordered_configs {
            let live_options = active.config_options();

            let matched = live_options.iter().find(|opt| {
                opt.id.eq_ignore_ascii_case(&config_id)
                    || opt
                        .category
                        .as_deref()
                        .is_some_and(|cat| cat.eq_ignore_ascii_case(&config_id))
                    || (is_thought_level_option_id(&config_id) && opt.is_thought_level())
            });

            let is_thought_opt = is_thought_level_option_id(&config_id)
                || matched.is_some_and(ChatConfigOption::is_thought_level);

            if is_thought_opt {
                had_explicit_thought = true;
            }

            // Claude Code's `initialize` response does not report the CLI's real `effortLevel`
            // (it synthesizes a `"high"` placeholder until `system/init` arrives), so an explicit
            // startup thought-level selection must still be dispatched even when it equals the
            // placeholder value.
            let force_thought_sync = is_thought_opt
                && is_startup_reconcile_pass
                && provider.ty() == ProviderType::Claude;

            let (target_id, already_matches) = match matched {
                Some(opt) => (
                    opt.id.clone(),
                    !force_thought_sync && opt.current_value == value,
                ),
                None => (config_id.clone(), false),
            };

            let is_model_opt = config_id.eq_ignore_ascii_case("model");
            let is_auto_model = is_model_opt && auto_injected_model_source.is_some();

            let require_model_switch = is_model_opt
                && !matches!(
                    auto_injected_model_source,
                    Some(StartupModelSource::SavedChat)
                );

            let record_manual = !is_auto_model;
            let sync_thought = is_model_opt && !is_auto_model && !had_explicit_thought;

            let live_current = matched.map(|opt| opt.current_value.as_str());

            debug!(
                chat_id = chat_id.as_str(),
                config_id = config_id.as_str(),
                target_id = target_id.as_str(),
                value = value.as_str(),
                live_current = ?live_current,
                already_matches,
                is_auto_model,
                require_model_switch,
                "evaluating queued pre-start config option"
            );

            if !already_matches {
                match active
                    .set_config_option_with_options(
                        target_id.clone(),
                        value.clone(),
                        record_manual,
                        sync_thought,
                    )
                    .await
                {
                    Ok(()) => {
                        debug!(
                            chat_id = chat_id.as_str(),
                            config_id = target_id.as_str(),
                            value = value.as_str(),
                            is_auto_model,
                            "applied queued pre-start config option"
                        );

                        if sync_thought {
                            synced_thought_during_model_switch = true;
                        }
                    }
                    Err(err) => {
                        warn!(
                            chat_id = chat_id.as_str(),
                            config_id = target_id.as_str(),
                            value = value.as_str(),
                            live_current = ?live_current,
                            is_auto_model,
                            require_model_switch,
                            error = %err,
                            "failed to apply queued pre-start config option"
                        );

                        if require_model_switch {
                            return Err(PromptActionError::from_chat_error(err));
                        }
                    }
                }
            } else if is_thought_opt {
                active
                    .record_matched_thought_level(value.clone(), record_manual)
                    .await;
            }
        }

        if !applied_default_thought && !had_explicit_thought && !synced_thought_during_model_switch
        {
            applied_default_thought = true;

            apply_configured_default_thought_level(
                active,
                provider,
                pre_start.saved_thought_level.as_deref(),
            )
            .await;
        } else if had_explicit_thought || synced_thought_during_model_switch {
            applied_default_thought = true;
        }

        if !pending_options_map.lock().contains_key(chat_id) {
            break;
        }
    }

    Ok(())
}

pub(super) async fn apply_configured_default_thought_level(
    active: &Arc<ActiveChat>,
    provider: &ProviderConfig,
    saved_thought_level: Option<&str>,
) {
    let settings = provider.models.as_ref();
    let live_options = active.config_options();

    let active_model = live_options
        .iter()
        .find(|opt| {
            opt.id.eq_ignore_ascii_case("model")
                || opt
                    .category
                    .as_deref()
                    .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
        })
        .map(|opt| opt.current_value.as_str());

    let spec = settings.and_then(|s| active_model.and_then(|slug| s.thought_level_spec(slug)));

    if spec.is_some_and(|s| s.supported == ModelThoughtLevelsPolicy::Disabled) {
        return;
    }

    let custom_allowed: Option<Vec<String>> = match spec.map(|s| &s.supported) {
        Some(ModelThoughtLevelsPolicy::Custom { levels }) => {
            let values: Vec<String> = levels
                .iter()
                .map(|entry| entry.value.trim().to_string())
                .filter(|val| !val.is_empty())
                .collect();

            (!values.is_empty()).then_some(values)
        }
        _ => None,
    };

    let thought_opt = live_options.iter().find(|opt| opt.is_thought_level());

    let (thought_id, current_value) = match thought_opt {
        Some(opt) => (opt.id.clone(), opt.current_value.as_str()),
        None if custom_allowed.is_some() => ("thought_level".to_string(), ""),
        None => return,
    };

    let is_choice_allowed = |candidate: &str| -> bool {
        if let Some(allowed) = &custom_allowed {
            allowed.iter().any(|choice| choice == candidate)
        } else if let Some(opt) = thought_opt
            && !opt.options.is_empty()
        {
            opt.options.iter().any(|choice| choice.value == candidate)
        } else {
            true
        }
    };

    let desired = [
        saved_thought_level,
        spec.and_then(|s| s.default_level.as_deref()),
        settings.and_then(|s| s.default_thought_level.as_deref()),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|val| !val.is_empty())
    .find(|candidate| is_choice_allowed(candidate));

    let Some(desired_effort) = desired else {
        return;
    };

    // Claude Code synthesizes a `"high"` placeholder before `system/init` reports the CLI's real
    // `effortLevel`, so always push configured defaults on startup instead of skipping on match.
    if provider.ty() != ProviderType::Claude && current_value == desired_effort {
        return;
    }

    if let Err(err) = active
        .set_config_option_with_options(
            thought_id.clone(),
            desired_effort.to_string(),
            false,
            false,
        )
        .await
    {
        warn!(
            config_id = thought_id.as_str(),
            effort = desired_effort,
            error = %err,
            "failed to apply configured default thought level"
        );
    }
}

pub(super) fn find_config_option_value(options: &[ChatConfigOption], key: &str) -> Option<String> {
    options
        .iter()
        .find(|opt| {
            opt.id.eq_ignore_ascii_case(key)
                || opt
                    .category
                    .as_deref()
                    .is_some_and(|cat| cat.eq_ignore_ascii_case(key))
        })
        .map(|opt| opt.current_value.trim().to_string())
        .filter(|value| !value.is_empty())
}
