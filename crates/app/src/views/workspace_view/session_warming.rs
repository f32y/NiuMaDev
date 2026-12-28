//! Background harness warm-up, composer session-state projection, and view/draft cache pruning
//! for [`WorkspaceView`].

use std::collections::HashSet;

use gpui::{App, Context, SharedString};
use nmd_base::id::{ChatId, WorkspaceId};
use nmd_chat::provider_ops::{
    apply_pending_option_overlay, apply_provider_model_curation_with_ops,
    build_prestart_config_options_with_ops,
};
use nmd_chat_ui::{ForkBannerInfo, release_owner_html_previews};
use nmd_protocol::chat::{ChatPhase, ViewSlots};
use nmd_protocol::trust::WorkspaceTrustPrepareResult;
use nmd_storage::provider::ProviderConfig;
use tracing::warn;

use crate::app_state::ChatSummary;
use crate::views::app_actions::spawn_workspace_trust_prep;
use crate::views::composer_view::ComposerSessionState;
use crate::views::workspace_view::chat_session_host::resolve_chat_provider;
use crate::views::workspace_view::{ChatWorkspaceState, WorkspaceView};

impl WorkspaceView {
    pub(super) fn warm_chat_in_background(&mut self, chat: &ChatSummary, cx: &mut Context<Self>) {
        let (bridge, provider) = resolve_chat_provider(&self.store, &chat.provider_id, cx);

        let Some(provider) = provider.filter(|_| !bridge.is_chat_live(&chat.chat_id)) else {
            return;
        };

        let (chat_id, ws_id, cwd) = (
            chat.chat_id.clone(),
            chat.workspace_id.clone(),
            chat.cwd.clone(),
        );

        if let Some(bg_task) = spawn_workspace_trust_prep(&self.store, &ws_id, &provider, cx) {
            cx.spawn(async move |this, cx| {
                if matches!(
                    bg_task.await,
                    WorkspaceTrustPrepareResult::NeedsApproval { .. }
                ) {
                    return;
                }

                let _ = this.update(cx, |this, cx| {
                    if this.is_chat_open_and_awake(&chat_id, cx)
                        && !this.store.read(cx).runtime().is_chat_live(&chat_id)
                    {
                        this.start_background_warm_chat(chat_id, ws_id, cwd, provider, cx);
                    }
                });
            })
            .detach();

            return;
        }

        self.start_background_warm_chat(chat_id, ws_id, cwd, provider, cx);
    }

    fn start_background_warm_chat(
        &mut self,
        chat_id: ChatId,
        workspace_id: WorkspaceId,
        cwd: String,
        provider: ProviderConfig,
        cx: &mut Context<Self>,
    ) {
        let bridge = self.store.read(cx).runtime().clone();
        let this_weak = cx.weak_entity();
        let target_chat_id = chat_id.clone();

        bridge.warm_chat(
            chat_id,
            workspace_id,
            cwd,
            provider,
            cx,
            move |res, async_cx| {
                let _ = this_weak.update(async_cx, |this, cx| {
                    if !this.is_chat_open_and_awake(&target_chat_id, cx) {
                        return;
                    }

                    match res {
                        Ok(()) => {
                            this.sync_composer_if_active(&target_chat_id, cx);
                            this.check_external_sync_in_background(true, cx);
                        }
                        Err(err) if err.is_auth_required => {
                            this.set_auth_required(
                                &target_chat_id,
                                err.message,
                                None,
                                true,
                                false,
                                cx,
                            );
                        }
                        Err(err) => warn!(
                            chat_id = target_chat_id.as_str(),
                            error = err.message.as_str(),
                            "background harness warm-up after resume failed"
                        ),
                    }
                });
            },
        );
    }

    pub(super) fn sync_composer_models_refreshing(&mut self, cx: &mut Context<Self>) {
        let refreshing = {
            let store = self.store.read(cx);
            self.last_slice.active_chat.as_ref().is_some_and(|chat| {
                store
                    .provider_by_id(&chat.provider_id)
                    .is_some_and(|p| store.is_provider_models_refreshing(&p.id, cx))
            })
        };

        self.composer
            .update(cx, |c, cx| c.set_models_refreshing(refreshing, cx));
    }

    pub(super) fn build_composer_session_state(
        &self,
        chat: &ChatSummary,
        is_live: bool,
        slots: &ViewSlots,
        plan_docked: bool,
        cx: &App,
    ) -> ComposerSessionState {
        let mut state = ComposerSessionState::from_slots(
            self.last_slice.active_workspace.clone(),
            chat.provider_id.clone(),
            chat.provider_type,
            is_live,
            slots,
            plan_docked,
        )
        .with_chat_id(chat.chat_id.clone());

        let cache_key = (chat.provider_id.clone(), chat.workspace_id.clone());

        if !slots.commands.is_empty() {
            self.workspace_commands_cache
                .borrow_mut()
                .insert(cache_key, slots.commands.clone());
        } else if !is_live
            && let Some(cached) = self
                .workspace_commands_cache
                .borrow()
                .get(&cache_key)
                .cloned()
        {
            state.commands = cached;
        }

        let store = self.store.read(cx);
        let bridge = store.runtime();

        if let Some(provider) = store.provider_by_id(&chat.provider_id) {
            state.models_refreshing = store.is_provider_models_refreshing(&provider.id, cx);
            let discovered = store.provider_models(&provider.id);

            let mut effective = if let Some(harness) = bridge.harnesses().get(provider.ty()) {
                let config_ops = harness.config_ops();

                if !slots.config_options.is_empty() {
                    if is_live {
                        bridge.cache_provider_option_template(&provider.id, &slots.config_options);
                    }

                    apply_provider_model_curation_with_ops(
                        slots.config_options.clone(),
                        provider,
                        discovered,
                        config_ops,
                    )
                } else {
                    let template = bridge.provider_option_template(&provider.id);

                    build_prestart_config_options_with_ops(
                        provider,
                        discovered,
                        template.as_deref(),
                        chat.last_mode_id.as_deref(),
                        chat.last_model_id.as_deref(),
                        chat.last_thought_level.as_deref(),
                        config_ops,
                    )
                }
            } else {
                slots.config_options.clone()
            };

            if let Some(pending) = bridge.pending_chat_options(&chat.chat_id) {
                effective =
                    apply_pending_option_overlay(&effective, &pending, provider, discovered, |m| {
                        bridge
                            .chat_runtime_ref()
                            .thought_level_memory()
                            .lock()
                            .peek(&provider.id, m)
                    });
            }

            state.config_options = effective;
        }

        let chat_state = self.chat_states.get(&chat.chat_id);
        let is_reconnecting = chat_state.is_some_and(|s| s.reconnecting_auth);
        let auth_override = chat_state.and_then(|s| s.auth_override.as_ref());

        if is_reconnecting {
            state.phase = ChatPhase::AuthRequired;

            if state.last_error.is_none()
                && let Some(info) = auth_override
            {
                state.last_error = Some(info.error_message.clone());
            }
        } else if let Some(info) = auth_override
            && state.phase != ChatPhase::AuthRequired
        {
            state.phase = ChatPhase::AuthRequired;
            state.last_error = Some(info.error_message.clone());
        }

        state.auth_reconnecting = is_reconnecting;
        state.has_auth_retry_prompt = auth_override.is_some_and(|i| i.retry_prompt.is_some());

        state
    }

    pub(super) fn sync_composer_from_slots(
        &self,
        chat: &ChatSummary,
        is_live: bool,
        slots: &ViewSlots,
        plan_docked: bool,
        cx: &mut Context<Self>,
    ) {
        let next_state = self.build_composer_session_state(chat, is_live, slots, plan_docked, cx);
        self.composer
            .update(cx, |c, cx| c.sync_session(next_state, cx));
    }

    pub(super) fn sync_composer_for_active_chat(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.last_slice.active_chat.clone() else {
            return;
        };
        let Some(entry) = self.cached_views.get(&chat.chat_id) else {
            return;
        };

        let (slots, plan_docked) = {
            let p = entry.pane.read(cx);
            (p.slots().clone(), p.is_plan_docked())
        };

        let is_live = self.store.read(cx).runtime().is_chat_live(&chat.chat_id);
        self.sync_composer_from_slots(&chat, is_live, &slots, plan_docked, cx);
    }

    pub(super) fn active_chat_effective_phase(&self, chat: &ChatSummary, cx: &App) -> ChatPhase {
        match self
            .cached_views
            .get(&chat.chat_id)
            .map(|e| e.pane.read(cx).slots().phase)
        {
            Some(p) if p.is_working() => p,
            _ if chat.phase.is_working() => chat.phase,
            Some(p) => p,
            None => chat.phase,
        }
    }

    pub(super) fn prune_cached_views(&mut self, cx: &mut Context<Self>) {
        let mut evicted_owners = Vec::new();

        {
            let store = self.store.read(cx);
            let right_sidebar = self.right_sidebar.read(cx);
            let (bg_lru, chats) = (store.background_views(), store.chats());
            let is_awake = |id: &ChatId| chats.iter().any(|c| &c.chat_id == id && !c.hibernated);
            let is_live_side = |id: &ChatId| right_sidebar.has_live_side_chat(id);

            self.cached_views.retain(|id, entry| {
                let keep = is_awake(id) && bg_lru.contains(id);
                if !keep {
                    evicted_owners.push(entry.pane.entity_id());
                }
                keep
            });

            self.chat_states
                .retain(|id, _| is_awake(id) || is_live_side(id));

            if let Some(((sheet_id, _, _), _)) = self.subagent_sheet.current()
                && !is_awake(sheet_id)
                && !is_live_side(sheet_id)
            {
                self.subagent_sheet.close_immediately(cx);
            }
        }

        for owner_id in evicted_owners {
            release_owner_html_previews(owner_id, cx);
        }
    }

    pub(super) fn update_chat_state(
        &mut self,
        chat_id: &ChatId,
        f: impl FnOnce(&mut ChatWorkspaceState),
    ) {
        if let Some(state) = self.chat_states.get_mut(chat_id) {
            f(state);
            if state.is_empty() {
                self.chat_states.remove(chat_id);
            }
        }
    }

    pub(super) fn chat_state_mut(&mut self, chat_id: &ChatId) -> &mut ChatWorkspaceState {
        self.chat_states.entry(chat_id.clone()).or_default()
    }

    pub(super) fn prune_chat_state_if_empty(&mut self, chat_id: &ChatId) {
        self.update_chat_state(chat_id, |_| {});
    }

    pub(super) fn prune_composer_drafts(&self, cx: &mut Context<Self>) {
        let composer_ref = self.composer.read(cx);

        if composer_ref.saved_draft_count() == 0 && composer_ref.cached_history_count() == 0 {
            return;
        }

        let open_ids: HashSet<ChatId> = self
            .store
            .read(cx)
            .chats()
            .iter()
            .map(|c| c.chat_id.clone())
            .collect();
        self.composer.update(cx, |c, _| c.retain_drafts(&open_ids));
    }

    pub(super) fn resolve_fork_banner_info(&self, chat: &ChatSummary) -> Option<ForkBannerInfo> {
        Some(ForkBannerInfo {
            parent_chat_id: chat.parent_chat_id.clone()?,
            parent_title: self
                .last_slice
                .parent_chat_title
                .clone()
                .map(SharedString::from),
            parent_available: self.last_slice.parent_chat_available,
            forked_from_turn: chat.forked_from_turn,
            forked_from_item_id: chat.forked_from_item_id.clone(),
        })
    }
}
