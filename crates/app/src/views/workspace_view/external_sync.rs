//! Background external session modification checks, live reload, and dismissal RPC handlers.

use std::time::Instant;

use gpui::{Context, SharedString};
use nmd_base::id::ChatId;
use nmd_i18n::tr;

use crate::app_state::ChatSummary;
use crate::views::settings_helpers::OverlayToastExt;
use crate::views::workspace_view::{EXTERNAL_SYNC_FOCUS_THROTTLE, WorkspaceView};

impl WorkspaceView {
    pub(super) fn check_external_sync_in_background(
        &mut self,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        if !self
            .store
            .read(cx)
            .preferences()
            .monitor_external_session_changes
        {
            return;
        }

        let now = Instant::now();

        if !force
            && self.last_external_sync_check_at.is_some_and(|last| {
                now.saturating_duration_since(last) < EXTERNAL_SYNC_FOCUS_THROTTLE
            })
        {
            return;
        }

        self.last_external_sync_check_at = Some(now);

        let (bridge, chat_ids) = {
            let store = self.store.read(cx);
            (store.runtime().clone(), store.open_awake_chat_ids())
        };

        if chat_ids.is_empty() {
            return;
        }

        let store_weak = self.store.downgrade();

        bridge.check_external_sync_for_chats(chat_ids, cx, move |statuses, async_cx| {
            if !statuses.is_empty() {
                let _ = store_weak.update(async_cx, |s, cx| {
                    s.apply_external_sync_statuses(statuses, cx)
                });
            }
        });
    }

    pub(super) fn reload_external_chat(&mut self, chat_id: ChatId, cx: &mut Context<Self>) {
        let state = self.chat_state_mut(&chat_id);

        if state.reloading_external {
            return;
        }

        state.reloading_external = true;

        let (bridge, provider) = {
            let store = self.store.read(cx);

            let provider = store
                .chats()
                .iter()
                .find(|chat| chat.chat_id == chat_id)
                .and_then(|chat| store.provider_by_id(&chat.provider_id))
                .cloned();

            (store.runtime().clone(), provider)
        };

        cx.notify();
        let weak_self = cx.weak_entity();
        let target_chat_id = chat_id.clone();

        bridge.reload_external_chat(chat_id, provider, cx, move |result, async_cx| {
            let _ = weak_self.update(async_cx, |this, cx| {
                this.update_chat_state(&target_chat_id, |s| s.reloading_external = false);

                match result {
                    Ok((record, status)) => {
                        this.store.update(cx, |s, cx| {
                            s.apply_external_sync_statuses(vec![status], cx);
                        });
                        this.cached_views.remove(&target_chat_id);
                        this.attach_chat_entry(&ChatSummary::from(record), cx);

                        if this.active_chat_id.as_ref() == Some(&target_chat_id) {
                            this.sync_composer_for_active_chat(cx);
                            this.composer
                                .update(cx, |c, cx| c.reload_active_chat_history(cx));
                        }

                        let msg = tr!(cx, "external_sessions.toast_reloaded");
                        this.overlays.toast_ok(msg, None, cx);
                    }
                    Err(err) => {
                        let msg = tr!(cx, "external_sessions.toast_reload_failed");
                        this.overlays
                            .toast_err(msg, Some(SharedString::from(err)), cx);
                    }
                }

                cx.notify();
            });
        });
    }

    pub(super) fn dismiss_external_sync(&mut self, chat_id: ChatId, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).runtime().clone();
        let store_weak = self.store.downgrade();

        bridge.dismiss_external_sync(chat_id, cx, move |result, async_cx| {
            if let Ok(Some(status)) = result {
                let _ = store_weak.update(async_cx, |s, cx| {
                    s.apply_external_sync_statuses(vec![status], cx)
                });
            }
        });
    }
}
