//! Live session mode switching, config option updates, full-access overlay, and sticky thought levels.

use nmd_base::FieldPatch;
use nmd_protocol::chat::{ChatConfigOption, ConfigSelectOption, ViewSlotPatch};
use nmd_storage::provider::ModelThoughtLevelsPolicy;
use nmd_storage::records::ChatRecordPatch;

use super::ActiveChat;
use crate::drivers::is_elevated_permission_mode;
use crate::error::ChatError;
use crate::provider_ops::{find_discovered_thought_option, provider_has_custom_endpoint};
use crate::thought_level_memory::{is_thought_level_option_id, resolve_model_switch_thought_level};
use crate::time::now_ms;

pub(super) fn extract_selected_model_and_thought(
    options: &[ChatConfigOption],
) -> (Option<String>, Option<String>) {
    let model = options
        .iter()
        .find(|opt| opt.is_model())
        .map(|opt| opt.current_value.trim().to_string())
        .filter(|val| !val.is_empty());

    let thought = options
        .iter()
        .find(|opt| opt.is_thought_level())
        .map(|opt| opt.current_value.trim().to_string())
        .filter(|val| !val.is_empty());

    (model, thought)
}

pub(super) fn config_options_have_native_full_access(options: &[ChatConfigOption]) -> bool {
    options.iter().find(|opt| opt.is_mode()).is_some_and(|opt| {
        opt.options.iter().any(|choice| {
            choice.is_elevated_permission
                || is_elevated_permission_mode(&choice.value, Some(&choice.name))
        })
    })
}

pub(super) fn apply_client_full_access_overlay(
    options: &mut [ChatConfigOption],
    full_access_active: &mut bool,
) {
    if !*full_access_active {
        return;
    }

    for opt in options {
        if opt.is_mode() {
            if opt.current_value == "plan" {
                *full_access_active = false;
            } else {
                if !opt
                    .options
                    .iter()
                    .any(|choice| choice.value == "full-access")
                {
                    opt.options.push(
                        ConfigSelectOption::new("full-access", "Full access")
                            .with_description(
                                "Auto-approve all tool permission requests without asking.",
                            )
                            .with_elevated_permission(true),
                    );
                }

                opt.current_value = "full-access".to_string();
            }
        }
    }
}

impl ActiveChat {
    pub async fn set_mode(&self, mode_id: String) -> Result<(), ChatError> {
        let _config_guard = self.config_mutation_lock.lock().await;

        let (client, external_chat_id, chat_id, client_side_full_access, leave_plan_mode) = {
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

            let leave_plan = if use_client_side_full_access
                && mode_opt.is_some_and(|opt| opt.current_value == "plan")
            {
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
            } else {
                None
            };

            (
                client,
                core.external_chat_id.clone(),
                self.chat_id.clone(),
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
            let mut core = self.core.lock();

            core.full_access_active = client_side_full_access;
            core.last_mode_id = Some(mode_id.clone());

            let mut options = core.publisher.slots().config_options.clone();
            let mut updated = false;

            for opt in &mut options {
                if opt.is_mode() {
                    if client_side_full_access
                        && !opt
                            .options
                            .iter()
                            .any(|choice| choice.value == "full-access")
                    {
                        opt.options.push(
                            ConfigSelectOption::new("full-access", "Full access")
                                .with_description(
                                    "Auto-approve all tool permission requests without asking.",
                                )
                                .with_elevated_permission(true),
                        );

                        updated = true;
                    }

                    if opt.current_value != mode_id {
                        opt.current_value = mode_id.clone();
                        updated = true;
                    }
                }
            }

            if updated {
                core.publisher
                    .replace_slot(ViewSlotPatch::ConfigOptions(options));

                core.publisher.flush();
            }
        }

        let _ = self
            .db
            .write(move |db| {
                let patch = ChatRecordPatch {
                    last_mode_id: FieldPatch::Set(mode_id),
                    updated_at_ms: Some(now_ms()),
                    ..ChatRecordPatch::default()
                };

                db.update_chat(&chat_id, &patch)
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
            chat_id,
            provider_id,
            is_model_change,
            is_mode_change,
            is_thought_change,
        ) = {
            let core = self.core.lock();

            let current_options = &core.publisher.slots().config_options;

            let matched_option = current_options
                .iter()
                .find(|opt| opt.id.eq_ignore_ascii_case(&config_id));

            let is_model_change = config_id.eq_ignore_ascii_case("model")
                || matched_option.is_some_and(|opt| {
                    opt.category
                        .as_deref()
                        .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
                });

            let is_mode_change = config_id.eq_ignore_ascii_case("mode")
                || matched_option.is_some_and(|opt| {
                    opt.category
                        .as_deref()
                        .is_some_and(|cat| cat.eq_ignore_ascii_case("mode"))
                });

            if is_mode_change && core.publisher.slots().phase.is_working() {
                return Err(ChatError::invalid_request(
                    "Permissions cannot be changed while the agent is working",
                ));
            }

            let Some(client) = core.client.clone() else {
                return Err(ChatError::not_ready("Chat client is not running"));
            };

            let is_thought_change = is_thought_level_option_id(&config_id)
                || matched_option.is_some_and(ChatConfigOption::is_thought_level);

            (
                client,
                core.external_chat_id.clone(),
                self.chat_id.clone(),
                core.provider_id.clone(),
                is_model_change,
                is_mode_change,
                is_thought_change,
            )
        };

        let mut updated = client
            .set_config_option(external_chat_id.clone(), config_id.clone(), value.clone())
            .await?;

        // Flush any queued client events emitted before the RPC completed (such as an early
        // Claude `system/init` frame) so stale `ConfigOptionsUpdated` payloads cannot overwrite
        // the updated options returned by `set_config_option`.
        self.drain_pending_events().await;

        let mut synced_thought_value: Option<String> = None;

        {
            let mut core = self.core.lock();

            if !updated.is_empty() {
                core.driver_has_native_full_access =
                    config_options_have_native_full_access(&updated);

                apply_client_full_access_overlay(&mut updated, &mut core.full_access_active);

                core.publisher
                    .replace_slot(ViewSlotPatch::ConfigOptions(updated.clone()));

                core.publisher.flush();
            } else {
                let mut local_options = core.publisher.slots().config_options.clone();

                if let Some(opt) = local_options
                    .iter_mut()
                    .find(|opt| opt.id.eq_ignore_ascii_case(&config_id))
                    && opt.current_value != value
                {
                    opt.current_value = value.clone();

                    core.publisher
                        .replace_slot(ViewSlotPatch::ConfigOptions(local_options));

                    core.publisher.flush();
                }
            }
        }

        if is_thought_change {
            let mut core = self.core.lock();

            let (active_model, _) =
                extract_selected_model_and_thought(&core.publisher.slots().config_options);

            if record_manual {
                core.thought_level_tracker
                    .record_manual_selection(active_model.as_deref(), Some(&value));
            } else {
                core.thought_level_tracker
                    .seed_if_absent(active_model.as_deref(), Some(&value));
            }
        } else if is_model_change && sync_thought_on_model_switch {
            let provider_id_read = provider_id.clone();

            let (provider_settings, has_custom_endpoint, discovered_models) = self
                .db
                .read(move |db| {
                    let provider = db.get_provider(&provider_id_read)?;

                    let has_custom = provider.as_ref().is_some_and(provider_has_custom_endpoint);

                    let settings = provider.and_then(|p| p.models);

                    let cached = db
                        .list_provider_model_caches()?
                        .remove(&provider_id_read)
                        .unwrap_or_default();

                    Ok((settings, has_custom, cached))
                })
                .await
                .unwrap_or((None, false, Vec::new()));

            let spec = provider_settings
                .as_ref()
                .and_then(|settings| settings.thought_level_spec(&value));

            let is_disabled =
                spec.is_some_and(|s| s.supported == ModelThoughtLevelsPolicy::Disabled);

            let custom_supported: Option<Vec<String>> = match spec.map(|s| &s.supported) {
                Some(ModelThoughtLevelsPolicy::Custom { levels }) => {
                    let values: Vec<String> = levels
                        .iter()
                        .map(|opt| opt.value.trim().to_string())
                        .filter(|val| !val.is_empty())
                        .collect();

                    (!values.is_empty()).then_some(values)
                }
                _ => None,
            };

            let has_discovered_entry = discovered_models.iter().any(|entry| entry.slug == value);

            let discovered_thought_info: Option<(String, Vec<String>)> =
                find_discovered_thought_option(&discovered_models, &value).map(
                    |(id, _, _, choices)| {
                        let vals: Vec<String> = choices.iter().map(|c| c.value.clone()).collect();

                        (id.to_string(), vals)
                    },
                );

            let follow_up_plan = if is_disabled {
                None
            } else {
                let mut core = self.core.lock();

                let native_thought = core
                    .publisher
                    .slots()
                    .config_options
                    .iter()
                    .find(|opt| opt.is_thought_level())
                    .map(|thought_opt| {
                        let native_supported = if thought_opt.options.is_empty() {
                            None
                        } else {
                            Some(
                                thought_opt
                                    .options
                                    .iter()
                                    .map(|choice| choice.value.clone())
                                    .collect::<Vec<_>>(),
                            )
                        };

                        (
                            thought_opt.id.clone(),
                            thought_opt.current_value.clone(),
                            native_supported,
                        )
                    });

                let effective_target = if let Some(custom) = custom_supported {
                    match native_thought {
                        Some((thought_id, current_thought, _)) => {
                            Some((thought_id, current_thought, Some(custom)))
                        }
                        None => Some(("thought_level".to_string(), String::new(), Some(custom))),
                    }
                } else if has_custom_endpoint && has_discovered_entry {
                    discovered_thought_info.map(|(disc_id, disc_vals)| {
                        let (thought_id, current_thought) = match native_thought {
                            Some((id, current, _)) => (id, current),
                            None => (disc_id, String::new()),
                        };

                        (thought_id, current_thought, Some(disc_vals))
                    })
                } else {
                    match (native_thought, discovered_thought_info) {
                        (Some((thought_id, current_thought, native_supported)), _) => {
                            Some((thought_id, current_thought, native_supported))
                        }
                        (None, Some((disc_id, disc_vals))) => {
                            Some((disc_id, String::new(), Some(disc_vals)))
                        }
                        (None, None) => None,
                    }
                };

                effective_target.map(|(thought_id, current_thought, supported)| {
                    let sticky = core.thought_level_tracker.get_sticky(Some(&value));

                    (thought_id, current_thought, sticky, supported)
                })
            };

            if let Some((thought_id, current_thought, sticky, supported)) = follow_up_plan {
                let target_thought = resolve_model_switch_thought_level(
                    Some(&value),
                    provider_settings.as_ref(),
                    sticky.as_deref(),
                    None,
                    None,
                    supported.as_deref(),
                );

                if let Some(target) = target_thought {
                    if target != current_thought {
                        match client
                            .set_config_option(external_chat_id, thought_id.clone(), target.clone())
                            .await
                        {
                            Ok(mut follow_up_options) => {
                                self.drain_pending_events().await;

                                let mut core = self.core.lock();

                                if !follow_up_options.is_empty() {
                                    core.driver_has_native_full_access =
                                        config_options_have_native_full_access(&follow_up_options);

                                    apply_client_full_access_overlay(
                                        &mut follow_up_options,
                                        &mut core.full_access_active,
                                    );

                                    core.publisher.replace_slot(ViewSlotPatch::ConfigOptions(
                                        follow_up_options,
                                    ));
                                } else {
                                    let mut local_options =
                                        core.publisher.slots().config_options.clone();

                                    if let Some(opt) = local_options
                                        .iter_mut()
                                        .find(|opt| opt.id.eq_ignore_ascii_case(&thought_id))
                                    {
                                        opt.current_value = target.clone();
                                    }

                                    core.publisher
                                        .replace_slot(ViewSlotPatch::ConfigOptions(local_options));
                                }

                                core.thought_level_tracker
                                    .seed_if_absent(Some(&value), Some(&target));

                                core.publisher.flush();

                                synced_thought_value = Some(target);
                            }
                            Err(err) => {
                                tracing::debug!(
                                    chat_id = chat_id.as_str(),
                                    model = value.as_str(),
                                    thought_id = thought_id.as_str(),
                                    target = target.as_str(),
                                    error = %err,
                                    "failed to sync sticky thought level after model switch"
                                );
                            }
                        }
                    } else {
                        self.core
                            .lock()
                            .thought_level_tracker
                            .seed_if_absent(Some(&value), Some(&target));

                        synced_thought_value = Some(target);
                    }
                } else if !current_thought.trim().is_empty() {
                    self.core
                        .lock()
                        .thought_level_tracker
                        .seed_if_absent(Some(&value), Some(&current_thought));

                    synced_thought_value = Some(current_thought);
                }
            }
        }

        let mut patch = ChatRecordPatch::default();
        let mut persist_patch = false;

        if is_model_change {
            patch.last_model_id = FieldPatch::Set(value);

            if let Some(thought) = synced_thought_value {
                patch.last_thought_level = FieldPatch::Set(thought);
            }

            persist_patch = true;
        } else if is_thought_change {
            patch.last_thought_level = FieldPatch::Set(value);
            persist_patch = true;
        } else if is_mode_change {
            patch.last_mode_id = FieldPatch::Set(value);
            persist_patch = true;
        }

        if persist_patch {
            patch.updated_at_ms = Some(now_ms());

            let _ = self
                .db
                .write(move |db| db.update_chat(&chat_id, &patch))
                .await;
        }

        self.record_local_external_write_and_followup(false).await;

        Ok(())
    }

    /// Records an explicit pre-start thought-level choice that already matches the live backend
    /// value, updating sticky tracking and persisted `last_thought_level` without an extra RPC.
    pub async fn record_matched_thought_level(&self, value: String, record_manual: bool) {
        let chat_id = {
            let mut core = self.core.lock();

            let (active_model, _) =
                extract_selected_model_and_thought(&core.publisher.slots().config_options);

            if record_manual {
                core.thought_level_tracker
                    .record_manual_selection(active_model.as_deref(), Some(&value));
            } else {
                core.thought_level_tracker
                    .seed_if_absent(active_model.as_deref(), Some(&value));
            }

            self.chat_id.clone()
        };

        let patch = ChatRecordPatch {
            last_thought_level: FieldPatch::Set(value),
            updated_at_ms: Some(now_ms()),
            ..ChatRecordPatch::default()
        };

        let _ = self
            .db
            .write(move |db| db.update_chat(&chat_id, &patch))
            .await;
    }
}
