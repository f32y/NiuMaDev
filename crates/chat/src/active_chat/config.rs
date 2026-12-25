//! Live session mode switching, config option updates, full-access overlay, and sticky thought levels.

use nmd_base::FieldPatch;
use nmd_base::id::{ExternalChatId, ProviderId};
use nmd_protocol::chat::{ChatConfigOption, ConfigSelectOption, ViewSlotPatch};
use nmd_storage::provider::ModelThoughtLevelsPolicy;
use nmd_storage::records::ChatRecordPatch;

use super::{ActiveChat, ChatCore};
use crate::agent_client::SharedAgentClient;
use crate::drivers::is_elevated_permission_mode;
use crate::error::ChatError;
use crate::provider_ops::{
    provider_has_custom_endpoint, resolve_effective_thought_option_with_policy,
};
use crate::thought_level_memory::{is_thought_level_option_id, resolve_model_switch_thought_level};
use crate::time::now_ms;

fn find_trimmed_option_value(
    options: &[ChatConfigOption],
    predicate: impl Fn(&ChatConfigOption) -> bool,
) -> Option<String> {
    options
        .iter()
        .find(|opt| predicate(opt))
        .map(|opt| opt.current_value.trim().to_string())
        .filter(|val| !val.is_empty())
}

pub(super) fn extract_selected_model_and_thought(
    options: &[ChatConfigOption],
) -> (Option<String>, Option<String>) {
    (
        find_trimmed_option_value(options, ChatConfigOption::is_model),
        find_trimmed_option_value(options, ChatConfigOption::is_thought_level),
    )
}

pub(super) fn config_options_have_native_full_access(options: &[ChatConfigOption]) -> bool {
    options.iter().find(|opt| opt.is_mode()).is_some_and(|opt| {
        opt.options.iter().any(|choice| {
            choice.is_elevated_permission
                || is_elevated_permission_mode(&choice.value, Some(&choice.name))
        })
    })
}

fn ensure_full_access_choice(opt: &mut ChatConfigOption) -> bool {
    if opt
        .options
        .iter()
        .any(|choice| choice.value == "full-access")
    {
        return false;
    }

    opt.options.push(
        ConfigSelectOption::new("full-access", "Full access")
            .with_description("Auto-approve all tool permission requests without asking.")
            .with_elevated_permission(true),
    );

    true
}

pub(super) fn apply_client_full_access_overlay(
    options: &mut [ChatConfigOption],
    full_access_active: &mut bool,
) {
    if !*full_access_active {
        return;
    }

    for opt in options.iter_mut().filter(|opt| opt.is_mode()) {
        if opt.current_value == "plan" {
            *full_access_active = false;
        } else {
            ensure_full_access_choice(opt);
            opt.current_value = "full-access".to_string();
        }
    }
}

impl ChatCore {
    pub(super) fn set_config_options(&mut self, mut options: Vec<ChatConfigOption>) {
        self.driver_has_native_full_access = config_options_have_native_full_access(&options);
        apply_client_full_access_overlay(&mut options, &mut self.full_access_active);
        self.publisher
            .replace_slot(ViewSlotPatch::ConfigOptions(options));
    }

    fn apply_config_options_update(
        &mut self,
        updated: Vec<ChatConfigOption>,
        fallback: (&str, &str),
    ) -> bool {
        if !updated.is_empty() {
            self.set_config_options(updated);
            return true;
        }

        let (option_id, option_val) = fallback;
        let mut local_options = self.publisher.slots().config_options.clone();

        if let Some(opt) = local_options
            .iter_mut()
            .find(|opt| opt.id.eq_ignore_ascii_case(option_id))
            && opt.current_value != option_val
        {
            opt.current_value = option_val.to_string();
            self.publisher
                .replace_slot(ViewSlotPatch::ConfigOptions(local_options));
            return true;
        }

        false
    }

    fn record_thought_level_selection(&mut self, value: &str, record_manual: bool) {
        let (active_model, _) =
            extract_selected_model_and_thought(&self.publisher.slots().config_options);

        if record_manual {
            self.thought_level_tracker
                .record_manual_selection(active_model.as_deref(), Some(value));
        } else {
            self.thought_level_tracker
                .seed_if_absent(active_model.as_deref(), Some(value));
        }
    }
}

impl ActiveChat {
    pub async fn set_mode(&self, mode_id: String) -> Result<(), ChatError> {
        let _config_guard = self.config_mutation_lock.lock().await;

        let (client, external_chat_id, client_side_full_access, leave_plan_mode) = {
            let core = self.core.lock();

            if core.publisher.slots().phase.is_working() {
                return Err(ChatError::invalid_request(
                    "Permissions cannot be changed while the agent is working",
                ));
            }
            let Some(client) = core.client.clone() else {
                return Err(ChatError::not_ready("Chat client is not running"));
            };

            let mode_opt = core
                .publisher
                .slots()
                .config_options
                .iter()
                .find(|opt| opt.is_mode());

            let use_client_side_full_access = mode_id == "full-access"
                && !core.driver_has_native_full_access
                && core
                    .session_policy()
                    .supports_client_side_full_access_overlay;

            let leave_plan = (use_client_side_full_access
                && mode_opt.is_some_and(|opt| opt.current_value == "plan"))
            .then(|| {
                mode_opt.and_then(|opt| {
                    ["auto", "default", "ask"]
                        .iter()
                        .find_map(|preferred| {
                            opt.options
                                .iter()
                                .find(|choice| choice.value == *preferred)
                                .map(|choice| choice.value.clone())
                        })
                        .or_else(|| {
                            opt.options
                                .iter()
                                .find(|choice| {
                                    choice.value != "plan" && choice.value != "full-access"
                                })
                                .map(|choice| choice.value.clone())
                        })
                })
            })
            .flatten();

            (
                client,
                core.external_chat_id.clone(),
                use_client_side_full_access,
                leave_plan,
            )
        };

        if client_side_full_access {
            if let Some(non_plan_mode) = leave_plan_mode {
                client.set_mode(external_chat_id, non_plan_mode).await?;
            }
        } else {
            client.set_mode(external_chat_id, mode_id.clone()).await?;
        }

        {
            let mut core = self.lock_core_mut();
            core.full_access_active = client_side_full_access;
            core.last_mode_id = Some(mode_id.clone());
            let mut options = core.publisher.slots().config_options.clone();
            let mut updated = false;

            for opt in options.iter_mut().filter(|opt| opt.is_mode()) {
                if client_side_full_access {
                    updated |= ensure_full_access_choice(opt);
                }
                if opt.current_value != mode_id {
                    opt.current_value = mode_id.clone();
                    updated = true;
                }
            }

            if updated {
                core.publisher
                    .replace_slot(ViewSlotPatch::ConfigOptions(options));
                core.publisher.flush();
            }
        }

        self.persist_chat_patch(ChatRecordPatch {
            last_mode_id: FieldPatch::Set(mode_id),
            updated_at_ms: Some(now_ms()),
            ..ChatRecordPatch::default()
        })
        .await;

        self.record_local_external_write_and_followup(false).await;

        Ok(())
    }

    pub(crate) fn clear_session_sticky_thought_level(&self, model_slug: &str) {
        self.core
            .lock()
            .thought_level_tracker
            .clear_for_model(model_slug);
    }

    pub(crate) fn clear_all_session_sticky_thought_levels(&self) {
        self.core
            .lock()
            .thought_level_tracker
            .clear_all_session_sticky();
    }

    pub async fn set_config_option(
        &self,
        config_id: String,
        value: String,
    ) -> Result<(), ChatError> {
        self.set_config_option_with_options(config_id, value, true, true)
            .await
    }

    /// Updates a chat config option with explicit control over whether the change records into
    /// cross-chat sticky thought-level memory (`record_manual`) and whether switching `model`
    /// automatically dispatches a follow-up thought-level sync (`sync_thought_on_model_switch`).
    pub async fn set_config_option_with_options(
        &self,
        config_id: String,
        value: String,
        record_manual: bool,
        sync_thought_on_model_switch: bool,
    ) -> Result<(), ChatError> {
        let _config_guard = self.config_mutation_lock.lock().await;

        let (
            client,
            external_chat_id,
            provider_id,
            is_model_change,
            is_mode_change,
            is_thought_change,
        ) = {
            let core = self.core.lock();

            let matched = core
                .publisher
                .slots()
                .config_options
                .iter()
                .find(|opt| opt.id.eq_ignore_ascii_case(&config_id));

            let is_model_change = config_id.eq_ignore_ascii_case("model")
                || matched.is_some_and(ChatConfigOption::is_model);
            let is_mode_change = config_id.eq_ignore_ascii_case("mode")
                || matched.is_some_and(ChatConfigOption::is_mode);

            if is_mode_change && core.publisher.slots().phase.is_working() {
                return Err(ChatError::invalid_request(
                    "Permissions cannot be changed while the agent is working",
                ));
            }
            let Some(client) = core.client.clone() else {
                return Err(ChatError::not_ready("Chat client is not running"));
            };

            let is_thought_change = is_thought_level_option_id(&config_id)
                || matched.is_some_and(ChatConfigOption::is_thought_level);

            (
                client,
                core.external_chat_id.clone(),
                core.provider_id.clone(),
                is_model_change,
                is_mode_change,
                is_thought_change,
            )
        };

        let updated = client
            .set_config_option(external_chat_id.clone(), config_id.clone(), value.clone())
            .await?;

        // Flush any queued client events emitted before the RPC completed (such as an early
        // Claude `system/init` frame) so stale `ConfigOptionsUpdated` payloads cannot overwrite
        // the updated options returned by `set_config_option`.
        self.drain_pending_events().await;

        {
            let mut core = self.lock_core_mut();
            if core.apply_config_options_update(updated, (&config_id, &value)) {
                core.publisher.flush();
            }
        }

        let synced_thought_value = if is_thought_change {
            self.lock_core_mut()
                .record_thought_level_selection(&value, record_manual);
            None
        } else if is_model_change && sync_thought_on_model_switch {
            self.sync_thought_after_model_switch(&client, external_chat_id, &provider_id, &value)
                .await
        } else {
            None
        };

        let mut patch = ChatRecordPatch::default();

        if is_model_change {
            patch.last_model_id = FieldPatch::Set(value);
            if let Some(thought) = synced_thought_value {
                patch.last_thought_level = FieldPatch::Set(thought);
            }
        } else if is_thought_change {
            patch.last_thought_level = FieldPatch::Set(value);
        } else if is_mode_change {
            patch.last_mode_id = FieldPatch::Set(value);
        }

        if is_model_change || is_thought_change || is_mode_change {
            patch.updated_at_ms = Some(now_ms());
            self.persist_chat_patch(patch).await;
        }

        self.record_local_external_write_and_followup(false).await;

        Ok(())
    }

    async fn sync_thought_after_model_switch(
        &self,
        client: &SharedAgentClient,
        external_chat_id: ExternalChatId,
        provider_id: &ProviderId,
        model_slug: &str,
    ) -> Option<String> {
        let provider_id_read = provider_id.clone();

        let (provider_settings, has_custom_endpoint, discovered_models) = self
            .db
            .read(move |db| {
                let provider = db.get_provider(&provider_id_read)?;
                let has_custom = provider.as_ref().is_some_and(provider_has_custom_endpoint);
                let settings = provider.and_then(|p| p.models);
                let cached = db
                    .get_provider_model_cache(&provider_id_read)?
                    .unwrap_or_default();

                Ok((settings, has_custom, cached))
            })
            .await
            .unwrap_or((None, false, Vec::new()));

        let spec = provider_settings
            .as_ref()
            .and_then(|settings| settings.thought_level_spec(model_slug));

        if spec.is_some_and(|s| s.supported == ModelThoughtLevelsPolicy::Disabled) {
            return None;
        }

        let has_custom_levels = matches!(
            spec.map(|s| &s.supported),
            Some(ModelThoughtLevelsPolicy::Custom { levels })
                if levels.iter().any(|opt| !opt.value.trim().is_empty())
        );

        let has_discovered_entry = discovered_models
            .iter()
            .any(|entry| entry.slug == model_slug);

        let (thought_id, current_thought, sticky, supported) = {
            let mut core = self.core.lock();

            let native_opt = core
                .publisher
                .slots()
                .config_options
                .iter()
                .find(|opt| opt.is_thought_level());

            let effective_target = if !has_custom_levels
                && !(has_custom_endpoint && has_discovered_entry)
                && let Some(native) = native_opt
                && native.options.is_empty()
            {
                Some((native.id.clone(), native.current_value.clone(), None))
            } else {
                resolve_effective_thought_option_with_policy(
                    model_slug,
                    native_opt,
                    &discovered_models,
                    provider_settings.as_ref(),
                    None,
                    has_custom_endpoint,
                )
                .map(|eff| {
                    let current = native_opt
                        .map(|opt| opt.current_value.clone())
                        .unwrap_or_default();
                    let choices: Vec<String> = eff.options.into_iter().map(|c| c.value).collect();
                    (eff.id, current, Some(choices))
                })
            }?;

            let sticky = core.thought_level_tracker.get_sticky(Some(model_slug));

            (
                effective_target.0,
                effective_target.1,
                sticky,
                effective_target.2,
            )
        };

        let target_thought = resolve_model_switch_thought_level(
            Some(model_slug),
            provider_settings.as_ref(),
            sticky.as_deref(),
            None,
            None,
            supported.as_deref(),
        );

        let seeded_value = match target_thought {
            Some(target) if target != current_thought => match client
                .set_config_option(external_chat_id, thought_id.clone(), target.clone())
                .await
            {
                Ok(follow_up_options) => {
                    self.drain_pending_events().await;
                    let mut core = self.lock_core_mut();
                    core.apply_config_options_update(follow_up_options, (&thought_id, &target));
                    core.thought_level_tracker
                        .seed_if_absent(Some(model_slug), Some(&target));
                    core.publisher.flush();

                    return Some(target);
                }
                Err(err) => {
                    tracing::debug!(
                        chat_id = self.chat_id.as_str(),
                        model = model_slug,
                        thought_id = thought_id.as_str(),
                        target = target.as_str(),
                        error = %err,
                        "failed to sync sticky thought level after model switch"
                    );

                    return None;
                }
            },
            Some(target) => Some(target),
            None if !current_thought.trim().is_empty() => Some(current_thought),
            None => None,
        };

        if let Some(ref value) = seeded_value {
            self.core
                .lock()
                .thought_level_tracker
                .seed_if_absent(Some(model_slug), Some(value));
        }

        seeded_value
    }

    /// Records an explicit pre-start thought-level choice that already matches the live backend
    /// value, updating sticky tracking and persisted `last_thought_level` without an extra RPC.
    pub async fn record_matched_thought_level(&self, value: String, record_manual: bool) {
        self.lock_core_mut()
            .record_thought_level_selection(&value, record_manual);

        self.persist_chat_patch(ChatRecordPatch {
            last_thought_level: FieldPatch::Set(value),
            updated_at_ms: Some(now_ms()),
            ..ChatRecordPatch::default()
        })
        .await;
    }
}
