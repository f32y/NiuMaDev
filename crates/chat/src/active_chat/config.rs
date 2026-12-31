//! Serialized live session mode switching, config option updates, full-access overlay, and
//! sticky thought levels inside `SessionSupervisor`.

use std::sync::Arc;

use nmd_agent_core::harness::HarnessRegistry;
use nmd_agent_core::provider_env::{
    config_options_have_native_full_access, ensure_full_access_mode_choice_with_option,
    provider_has_custom_endpoint_with_ops,
};
use nmd_base::FieldUpdate;
use nmd_base::id::{ChatId, ExternalChatId, ProviderId};
use nmd_protocol::chat::{ChatConfigOption, ChatPhase, ConfigSelectOption, ViewSlotDelta};
use nmd_protocol::provider::ProviderType;
use nmd_storage::Database;
use nmd_storage::provider::ModelThoughtLevelsPolicy;
use nmd_storage::records::ChatRecordUpdate;
use tokio::sync::oneshot;

use crate::active_chat::supervisor::{InternalEvent, PendingConfigCmd, SessionSupervisor};
use crate::agent_client::{PromptOutcome, PromptStopReason, SharedAgentClient};
use crate::error::ChatError;
use crate::external_sessions::refresh_chat_sync_watermark;
use crate::provider_ops::resolve_effective_thought_option_with_policy;
use crate::thought_level_memory::{is_thought_level_option_id, resolve_model_switch_thought_level};
use crate::time::now_ms;

pub(super) struct ConfigStep1Outcome {
    pub(super) config_id: String,
    pub(super) value: String,
    pub(super) record_manual: bool,
    pub(super) sync_thought_on_model_switch: bool,
    pub(super) is_model_change: bool,
    pub(super) is_thought_change: bool,
    pub(super) external_chat_id: ExternalChatId,
    pub(super) provider_id: ProviderId,
    pub(super) client: SharedAgentClient,
    pub(super) result: Result<Vec<ChatConfigOption>, ChatError>,
    pub(super) reply: oneshot::Sender<Result<(), ChatError>>,
}

pub(super) enum ThoughtSyncRpcOutcome {
    Updated {
        thought_id: String,
        target: String,
        follow_up_options: Vec<ChatConfigOption>,
    },
    Seeded(Option<String>),
}

pub(super) struct ConfigThoughtSyncOutcome {
    pub(super) model_slug: String,
    pub(super) rpc_outcome: ThoughtSyncRpcOutcome,
    pub(super) reply: oneshot::Sender<Result<(), ChatError>>,
}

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

pub(super) fn harness_full_access_mode_choice(
    harnesses: &HarnessRegistry,
    provider_kind: ProviderType,
) -> ConfigSelectOption {
    harnesses
        .get(provider_kind)
        .map(|harness| harness.config_ops().full_access_mode_choice())
        .unwrap_or_else(|| {
            ConfigSelectOption::new("full-access", "Full access")
                .with_description("Auto-approve all tool permission requests without asking.")
                .with_elevated_permission(true)
        })
}

pub(super) fn resolve_client_full_access_mode(
    mode_id: &str,
    full_access_active: &mut bool,
    harnesses: &HarnessRegistry,
    provider_kind: ProviderType,
) -> Option<String> {
    if !*full_access_active {
        return None;
    }

    if mode_id == "plan" {
        *full_access_active = false;
        return None;
    }

    Some(harness_full_access_mode_choice(harnesses, provider_kind).value)
}

pub(super) fn apply_client_full_access_overlay(
    options: &mut [ChatConfigOption],
    full_access_active: &mut bool,
    harnesses: &HarnessRegistry,
    provider_kind: ProviderType,
) -> bool {
    if !*full_access_active {
        return false;
    }

    let full_access_choice = harness_full_access_mode_choice(harnesses, provider_kind);
    let mut updated = false;

    for opt in options.iter_mut().filter(|opt| opt.is_mode()) {
        if let Some(overlay_mode) = resolve_client_full_access_mode(
            &opt.current_value,
            full_access_active,
            harnesses,
            provider_kind,
        ) {
            updated |= ensure_full_access_mode_choice_with_option(opt, full_access_choice.clone());

            if opt.current_value != overlay_mode {
                opt.current_value = overlay_mode;
                updated = true;
            }
        }
    }

    updated
}

impl SessionSupervisor {
    pub(super) fn set_config_options(&mut self, mut options: Vec<ChatConfigOption>) {
        self.config.driver_has_native_full_access =
            config_options_have_native_full_access(&options);

        apply_client_full_access_overlay(
            &mut options,
            &mut self.config.full_access_active,
            &self.harnesses,
            self.conn.provider_kind,
        );

        self.publisher
            .replace_slot(ViewSlotDelta::ConfigOptions(options));
    }

    pub(super) fn apply_mode_changed(&mut self, mode_id: String) {
        let mut options = self.publisher.slots().config_options.clone();
        let mut has_mode_opt = false;

        for opt in options.iter_mut().filter(|opt| opt.is_mode()) {
            opt.current_value = mode_id.clone();
            has_mode_opt = true;
        }

        let effective_mode = if has_mode_opt {
            apply_client_full_access_overlay(
                &mut options,
                &mut self.config.full_access_active,
                &self.harnesses,
                self.conn.provider_kind,
            );

            options
                .iter()
                .find(|opt| opt.is_mode())
                .map(|opt| opt.current_value.clone())
                .unwrap_or(mode_id)
        } else {
            resolve_client_full_access_mode(
                &mode_id,
                &mut self.config.full_access_active,
                &self.harnesses,
                self.conn.provider_kind,
            )
            .unwrap_or(mode_id)
        };

        self.config.last_mode_id = Some(effective_mode);
        self.publisher
            .replace_slot(ViewSlotDelta::ConfigOptions(options));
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
                .replace_slot(ViewSlotDelta::ConfigOptions(local_options));
            return true;
        }

        false
    }

    fn normalize_model_slug(&self, slug: &str) -> String {
        self.harnesses
            .get(self.conn.provider_kind)
            .map(|h| h.config_ops().normalize_current_model_slug(slug))
            .unwrap_or_else(|| slug.to_string())
    }

    fn record_thought_level_selection(&mut self, value: &str, record_manual: bool) {
        let (active_model, _) =
            extract_selected_model_and_thought(&self.publisher.slots().config_options);
        let normalized_model = active_model
            .as_deref()
            .map(|slug| self.normalize_model_slug(slug));

        if record_manual {
            self.config
                .thought_level_tracker
                .record_manual_selection(normalized_model.as_deref(), Some(value));
        } else {
            self.config
                .thought_level_tracker
                .seed_if_absent(normalized_model.as_deref(), Some(value));
        }
    }

    pub(super) fn enqueue_or_start_config_cmd(&mut self, cmd: PendingConfigCmd) {
        if self.config.config_in_flight {
            self.config.pending_config_cmds.push_back(cmd);
            return;
        }

        self.start_config_cmd(cmd);
    }

    fn start_config_cmd(&mut self, cmd: PendingConfigCmd) {
        match cmd {
            PendingConfigCmd::SetMode { mode_id, reply } => {
                if self.publisher.slots().phase.is_working() {
                    let _ = reply.send(Err(ChatError::invalid_request(
                        "Permissions cannot be changed while the agent is working",
                    )));
                    self.pump_pending_config_or_turn();
                    return;
                }

                let Some(client) = self.conn.client.clone() else {
                    let _ = reply.send(Err(ChatError::not_ready("Chat client is not running")));
                    self.pump_pending_config_or_turn();
                    return;
                };

                let mode_opt = self
                    .publisher
                    .slots()
                    .config_options
                    .iter()
                    .find(|opt| opt.is_mode());

                let full_access_value =
                    harness_full_access_mode_choice(&self.harnesses, self.conn.provider_kind).value;

                let client_side_full_access = mode_id == full_access_value
                    && !self.config.driver_has_native_full_access
                    && self
                        .session_policy()
                        .supports_client_side_full_access_overlay;

                let leave_plan_mode = (client_side_full_access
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
                                        choice.value != "plan" && choice.value != full_access_value
                                    })
                                    .map(|choice| choice.value.clone())
                            })
                    })
                })
                .flatten();

                let external_chat_id = self.conn.external_chat_id.clone();
                let internal_tx = self.internal_tx.clone();
                self.config.config_in_flight = true;

                tokio::spawn(async move {
                    let result = if client_side_full_access {
                        if let Some(non_plan_mode) = leave_plan_mode {
                            client.set_mode(external_chat_id, non_plan_mode).await
                        } else {
                            Ok(())
                        }
                    } else {
                        client.set_mode(external_chat_id, mode_id.clone()).await
                    };

                    let _ = internal_tx.send(InternalEvent::SetModeRpcFinished {
                        mode_id,
                        client_side_full_access,
                        result,
                        reply,
                    });
                });
            }
            PendingConfigCmd::SetConfigOption {
                config_id,
                value,
                record_manual,
                sync_thought_on_model_switch,
                reply,
            } => {
                let matched = self
                    .publisher
                    .slots()
                    .config_options
                    .iter()
                    .find(|opt| opt.id.eq_ignore_ascii_case(&config_id));

                let is_model_change = config_id.eq_ignore_ascii_case("model")
                    || matched.is_some_and(ChatConfigOption::is_model);
                let is_mode_change = config_id.eq_ignore_ascii_case("mode")
                    || matched.is_some_and(ChatConfigOption::is_mode);

                if is_mode_change {
                    self.start_config_cmd(PendingConfigCmd::SetMode {
                        mode_id: value,
                        reply,
                    });
                    return;
                }

                let Some(client) = self.conn.client.clone() else {
                    let _ = reply.send(Err(ChatError::not_ready("Chat client is not running")));
                    self.pump_pending_config_or_turn();
                    return;
                };

                let is_thought_change = is_thought_level_option_id(&config_id)
                    || matched.is_some_and(ChatConfigOption::is_thought_level);

                let external_chat_id = self.conn.external_chat_id.clone();
                let provider_id = self.conn.provider_id.clone();
                let internal_tx = self.internal_tx.clone();
                self.config.config_in_flight = true;

                tokio::spawn(async move {
                    let result = client
                        .set_config_option(
                            external_chat_id.clone(),
                            config_id.clone(),
                            value.clone(),
                        )
                        .await;

                    let _ = internal_tx.send(InternalEvent::SetConfigOptionStep1Done(Box::new(
                        ConfigStep1Outcome {
                            config_id,
                            value,
                            record_manual,
                            sync_thought_on_model_switch,
                            is_model_change,
                            is_thought_change,
                            external_chat_id,
                            provider_id,
                            client,
                            result,
                            reply,
                        },
                    )));
                });
            }
        }
    }

    pub(super) async fn handle_set_mode_rpc_finished(
        &mut self,
        mode_id: String,
        client_side_full_access: bool,
        result: Result<(), ChatError>,
        reply: oneshot::Sender<Result<(), ChatError>>,
    ) {
        self.drain_client_events_inline().await;

        if let Err(err) = result {
            self.config.config_in_flight = false;
            let _ = reply.send(Err(err));
            self.pump_pending_config_or_turn();
            return;
        }

        if self.conn.closed || self.conn.tearing_down {
            self.config.config_in_flight = false;
            let _ = reply.send(Err(ChatError::not_ready("Chat is closed")));
            return;
        }

        self.config.full_access_active = client_side_full_access;
        self.config.last_mode_id = Some(mode_id.clone());
        let mut options = self.publisher.slots().config_options.clone();
        let mut updated = false;

        let full_access_choice =
            harness_full_access_mode_choice(&self.harnesses, self.conn.provider_kind);

        for opt in options.iter_mut().filter(|opt| opt.is_mode()) {
            if client_side_full_access {
                updated |=
                    ensure_full_access_mode_choice_with_option(opt, full_access_choice.clone());
            }
            if opt.current_value != mode_id {
                opt.current_value = mode_id.clone();
                updated = true;
            }
        }

        if updated {
            self.publisher
                .replace_slot(ViewSlotDelta::ConfigOptions(options));
            self.publisher.flush();
            self.commit_state_change(true);
        }

        self.config.config_in_flight = false;
        self.pump_pending_config_or_turn();

        let patch = ChatRecordUpdate {
            last_mode_id: FieldUpdate::Set(mode_id),
            updated_at_ms: Some(now_ms()),
            ..ChatRecordUpdate::default()
        };
        self.spawn_persist_config_update_and_reply(Some(patch), reply);
    }

    pub(super) async fn handle_set_config_option_step1_done(
        &mut self,
        outcome: ConfigStep1Outcome,
    ) {
        let ConfigStep1Outcome {
            config_id,
            value,
            record_manual,
            sync_thought_on_model_switch,
            is_model_change,
            is_thought_change,
            external_chat_id,
            provider_id,
            client,
            result,
            reply,
        } = outcome;

        // Drain queued client events emitted before the RPC completed (such as an early
        // Claude `system/init` frame) so stale `ConfigOptionsUpdated` payloads cannot overwrite
        // the updated options returned by `set_config_option`.
        self.drain_client_events_inline().await;

        let updated = match result {
            Ok(updated) => updated,
            Err(err) => {
                self.config.config_in_flight = false;
                let _ = reply.send(Err(err));
                self.pump_pending_config_or_turn();
                return;
            }
        };

        if self.conn.closed || self.conn.tearing_down {
            self.config.config_in_flight = false;
            let _ = reply.send(Err(ChatError::not_ready("Chat is closed")));
            return;
        }

        if self.apply_config_options_update(updated, (&config_id, &value)) {
            self.publisher.flush();
            self.commit_state_change(true);
        }

        if is_thought_change {
            self.record_thought_level_selection(&value, record_manual);
            self.config.config_in_flight = false;
            self.pump_pending_config_or_turn();

            let patch = ChatRecordUpdate {
                last_thought_level: FieldUpdate::Set(value),
                updated_at_ms: Some(now_ms()),
                ..ChatRecordUpdate::default()
            };
            self.spawn_persist_config_update_and_reply(Some(patch), reply);

            return;
        }

        if is_model_change && sync_thought_on_model_switch {
            let native_opt = self
                .publisher
                .slots()
                .config_options
                .iter()
                .find(|opt| opt.is_thought_level())
                .cloned();

            let sticky_key = self.normalize_model_slug(&value);

            let sticky = self
                .config
                .thought_level_tracker
                .get_sticky(Some(&sticky_key))
                .or_else(|| self.config.thought_level_tracker.get_sticky(Some(&value)));

            let db = self.db.clone();
            let harnesses = Arc::clone(&self.harnesses);
            let chat_id = self.chat_id.clone();
            let internal_tx = self.internal_tx.clone();
            let model_slug = value;

            tokio::spawn(async move {
                let rpc_outcome = run_thought_sync_after_model_switch(
                    &db,
                    &harnesses,
                    &chat_id,
                    &client,
                    external_chat_id,
                    &provider_id,
                    &model_slug,
                    native_opt.as_ref(),
                    sticky.as_deref(),
                )
                .await;

                let _ = internal_tx.send(InternalEvent::SetConfigOptionThoughtSyncDone(Box::new(
                    ConfigThoughtSyncOutcome {
                        model_slug,
                        rpc_outcome,
                        reply,
                    },
                )));
            });

            return;
        }

        self.config.config_in_flight = false;
        self.pump_pending_config_or_turn();

        let patch = is_model_change.then(|| ChatRecordUpdate {
            last_model_id: FieldUpdate::Set(value),
            updated_at_ms: Some(now_ms()),
            ..ChatRecordUpdate::default()
        });

        self.spawn_persist_config_update_and_reply(patch, reply);
    }

    pub(super) async fn handle_set_config_option_thought_sync_done(
        &mut self,
        outcome: ConfigThoughtSyncOutcome,
    ) {
        let ConfigThoughtSyncOutcome {
            model_slug,
            rpc_outcome,
            reply,
        } = outcome;

        self.drain_client_events_inline().await;

        let normalized_slug = self.normalize_model_slug(&model_slug);

        let synced_thought_value = match rpc_outcome {
            ThoughtSyncRpcOutcome::Updated {
                thought_id,
                target,
                follow_up_options,
            } => {
                if !self.conn.closed && !self.conn.tearing_down {
                    self.apply_config_options_update(follow_up_options, (&thought_id, &target));
                    self.config
                        .thought_level_tracker
                        .seed_if_absent(Some(&normalized_slug), Some(&target));
                    self.publisher.flush();
                    self.commit_state_change(true);
                }

                Some(target)
            }
            ThoughtSyncRpcOutcome::Seeded(seeded) => {
                if let Some(ref value) = seeded {
                    self.config
                        .thought_level_tracker
                        .seed_if_absent(Some(&normalized_slug), Some(value));
                }

                seeded
            }
        };

        self.config.config_in_flight = false;
        self.pump_pending_config_or_turn();

        let mut patch = ChatRecordUpdate {
            last_model_id: FieldUpdate::Set(model_slug),
            updated_at_ms: Some(now_ms()),
            ..ChatRecordUpdate::default()
        };

        if let Some(thought) = synced_thought_value {
            patch.last_thought_level = FieldUpdate::Set(thought);
        }

        self.spawn_persist_config_update_and_reply(Some(patch), reply);
    }

    pub(super) fn pump_pending_config_or_turn(&mut self) {
        if self.config.config_in_flight {
            return;
        }

        if let Some(next_cfg) = self.config.pending_config_cmds.pop_front() {
            self.start_config_cmd(next_cfg);
            return;
        }

        if let Some(dispatch) = self.config.pending_turn_dispatch.take() {
            if self.conn.closed || self.conn.tearing_down || dispatch.turn_gen != self.turn.turn_gen
            {
                return;
            }

            if self.publisher.slots().phase == ChatPhase::Cancelling {
                let _ = self.internal_tx.send(InternalEvent::TurnRpcFinished {
                    turn_gen: dispatch.turn_gen,
                    result: Ok(PromptOutcome {
                        stop_reason: PromptStopReason::Cancelled,
                        usage: None,
                    }),
                    started_at_ms: dispatch.started_at_ms,
                });

                return;
            }

            self.spawn_turn_dispatch(dispatch);
        }
    }

    pub(super) fn handle_record_matched_thought_level(
        &mut self,
        value: String,
        record_manual: bool,
        reply: oneshot::Sender<()>,
    ) {
        self.record_thought_level_selection(&value, record_manual);

        let db = self.db.clone();
        let chat_id = self.chat_id.clone();

        let patch = ChatRecordUpdate {
            last_thought_level: FieldUpdate::Set(value),
            updated_at_ms: Some(now_ms()),
            ..ChatRecordUpdate::default()
        };

        tokio::spawn(async move {
            let _ = db.write(move |db| db.update_chat(&chat_id, &patch)).await;
            let _ = reply.send(());
        });
    }

    fn spawn_persist_config_update_and_reply(
        &mut self,
        patch: Option<ChatRecordUpdate>,
        reply: oneshot::Sender<Result<(), ChatError>>,
    ) {
        let should_sync_watermark = self.should_sync_external_watermark();

        if should_sync_watermark {
            self.note_local_external_activity();
            self.cancel_external_watermark();
        }

        let db = self.db.clone();
        let chat_id = self.chat_id.clone();
        let internal_tx = self.internal_tx.clone();

        tokio::spawn(async move {
            if let Some(patch) = patch {
                let chat_id_write = chat_id.clone();
                let _ = db
                    .write(move |db| db.update_chat(&chat_id_write, &patch))
                    .await;
            }

            if should_sync_watermark {
                let refreshed = refresh_chat_sync_watermark(&db, &chat_id, true)
                    .await
                    .unwrap_or(false);

                if refreshed {
                    let (done_tx, done_rx) = oneshot::channel();
                    let _ = internal_tx.send(InternalEvent::LocalExternalWriteRecorded {
                        refreshed,
                        reply: done_tx,
                    });
                    let _ = done_rx.await;
                }
            }

            let _ = reply.send(Ok(()));
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_thought_sync_after_model_switch(
    db: &Database,
    harnesses: &Arc<HarnessRegistry>,
    chat_id: &ChatId,
    client: &SharedAgentClient,
    external_chat_id: ExternalChatId,
    provider_id: &ProviderId,
    model_slug: &str,
    native_opt: Option<&ChatConfigOption>,
    sticky: Option<&str>,
) -> ThoughtSyncRpcOutcome {
    let provider_id_read = provider_id.clone();
    let harnesses_read = Arc::clone(harnesses);

    let (provider_type, provider_settings, has_custom_endpoint, discovered_models) = db
        .read(move |db| {
            let provider = db.get_provider(&provider_id_read)?;
            let ty = provider.as_ref().map(|p| p.ty());

            let has_custom = provider.as_ref().is_some_and(|p| {
                harnesses_read
                    .get(p.ty())
                    .is_some_and(|h| provider_has_custom_endpoint_with_ops(p, h.config_ops()))
            });

            let settings = provider.and_then(|p| p.models);
            let cached = db
                .get_provider_model_cache(&provider_id_read)?
                .unwrap_or_default();

            Ok((ty, settings, has_custom, cached))
        })
        .await
        .unwrap_or((None, None, false, Vec::new()));

    let normalized_slug = provider_type
        .and_then(|ty| harnesses.get(ty))
        .map(|h| h.config_ops().normalize_current_model_slug(model_slug))
        .unwrap_or_else(|| model_slug.to_string());
    let effective_slug = normalized_slug.as_str();

    let spec = provider_settings
        .as_ref()
        .and_then(|settings| settings.thought_level_spec(effective_slug));

    if spec.is_some_and(|s| s.supported == ModelThoughtLevelsPolicy::Disabled) {
        return ThoughtSyncRpcOutcome::Seeded(None);
    }

    let has_custom_levels = matches!(
        spec.map(|s| &s.supported),
        Some(ModelThoughtLevelsPolicy::Custom { levels })
            if levels.iter().any(|opt| !opt.value.trim().is_empty())
    );

    let has_discovered_entry = discovered_models
        .iter()
        .any(|entry| entry.slug == effective_slug);

    let effective_target = if !has_custom_levels
        && !(has_custom_endpoint && has_discovered_entry)
        && let Some(native) = native_opt
        && native.options.is_empty()
    {
        Some((native.id.clone(), native.current_value.clone(), None))
    } else {
        resolve_effective_thought_option_with_policy(
            effective_slug,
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
    };

    let Some((thought_id, current_thought, supported)) = effective_target else {
        return ThoughtSyncRpcOutcome::Seeded(None);
    };

    let target_thought = resolve_model_switch_thought_level(
        Some(effective_slug),
        provider_settings.as_ref(),
        sticky,
        None,
        None,
        supported.as_deref(),
    );

    match target_thought {
        Some(target) if target != current_thought => match client
            .set_config_option(external_chat_id, thought_id.clone(), target.clone())
            .await
        {
            Ok(follow_up_options) => ThoughtSyncRpcOutcome::Updated {
                thought_id,
                target,
                follow_up_options,
            },
            Err(err) => {
                tracing::debug!(
                    chat_id = chat_id.as_str(),
                    model = model_slug,
                    thought_id = thought_id.as_str(),
                    target = target.as_str(),
                    error = %err,
                    "failed to sync sticky thought level after model switch"
                );

                ThoughtSyncRpcOutcome::Seeded(None)
            }
        },
        Some(target) => ThoughtSyncRpcOutcome::Seeded(Some(target)),
        None if !current_thought.trim().is_empty() => {
            ThoughtSyncRpcOutcome::Seeded(Some(current_thought))
        }
        None => ThoughtSyncRpcOutcome::Seeded(None),
    }
}
