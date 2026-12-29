//! Composer prompt submission, steer/queue routing, and queued/model panel synchronization.

use gpui::{Context, Window};
use nmd_chat_ui::parse_client_command;
use nmd_protocol::chat::ChatPhase;
use nmd_storage::preferences::BusySubmitBehavior;

use crate::app_runtime::now_ms;
use crate::views::composer_view::layout::partition_config_options;
use crate::views::composer_view::{ComposerEvent, ComposerView};

impl ComposerView {
    pub fn submit_current(&mut self, window: &Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text().to_string();

        if self.handle_submit_text_with_steer(&text, Some(window), None, cx) {
            self.clear_draft(window, cx);
        }
    }

    fn try_handle_edit_or_client_command(
        &mut self,
        raw: &str,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.editing_queued_id.is_some() {
            self.save_edit_queued_prompt(raw, window, cx);
            return true;
        }

        if let Some(command) = parse_client_command(raw, self.client_command_capabilities()) {
            self.dismiss_completion(cx);
            if let Some(window) = window {
                self.clear_draft(window, cx);
            }
            cx.emit(ComposerEvent::ExecuteClientCommand(command));
            return true;
        }

        false
    }

    pub(super) fn handle_submit_text_with_steer(
        &mut self,
        raw: &str,
        window: Option<&Window>,
        steer_override: Option<bool>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.try_handle_edit_or_client_command(raw, window, cx) {
            return false;
        }

        if self.is_workspace_missing() {
            return false;
        }

        let trimmed = raw.trim();

        if !self.draft.state.has_payload(trimmed) {
            return false;
        }

        let steer = steer_override.unwrap_or_else(|| {
            self.is_running() && self.prefs.busy_submit_behavior == BusySubmitBehavior::Steer
        });
        let (attachments, references) = (
            self.draft.state.attachments.clone(),
            self.draft.state.references.clone(),
        );
        self.dismiss_completion(cx);

        let check_now = now_ms();

        if !self.session.phase.is_working()
            && let Some(live_check) = self.evaluate_cache_expiry_at(check_now)
            && live_check.expired
        {
            self.cache_clock_ms = check_now;
            self.report_height_if_changed(cx);
            self.sync_cache_expiry_timer(cx);

            cx.emit(ComposerEvent::ConfirmCacheExpiredSubmit {
                text: trimmed.to_string(),
                attachments,
                references,
                steer,
                elapsed_ms: live_check.elapsed_ms,
                ttl_minutes: live_check.ttl_minutes,
            });

            cx.notify();

            return false;
        }

        self.record_submitted_prompt(None, trimmed, cx);

        cx.emit(ComposerEvent::SubmitPrompt {
            text: trimmed.to_string(),
            attachments,
            references,
            steer,
        });

        true
    }

    pub(super) fn handle_alternate_submit(
        &mut self,
        raw: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.try_handle_edit_or_client_command(raw, Some(window), cx) {
            return;
        }

        let has_content = self.draft.state.has_payload(raw);

        if self.is_running() {
            if has_content {
                let opposite = self.prefs.busy_submit_behavior != BusySubmitBehavior::Steer;
                self.handle_submit_text_with_steer(raw, Some(window), Some(opposite), cx);
            } else if self.session.phase != ChatPhase::Cancelling
                && let Some(first) = self
                    .session
                    .queued_prompts
                    .first()
                    .filter(|item| item.editing != Some(true))
            {
                cx.emit(ComposerEvent::SteerQueuedPrompt(first.id.clone()));
            }
        } else if has_content {
            self.handle_submit_text_with_steer(raw, Some(window), None, cx);
        }
    }

    pub(super) fn edit_last_queued_prompt_if_empty(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.editing_queued_id.is_some()
            || self.draft.history.is_browsing()
            || !self.draft.state.is_empty()
            || !self.input.read(cx).text().is_empty()
        {
            return false;
        }
        let Some(last_id) = self
            .session
            .queued_prompts
            .iter()
            .rev()
            .find(|item| item.editing != Some(true))
            .map(|item| item.id.clone())
        else {
            return false;
        };

        self.begin_edit_queued_prompt(last_id, window, cx);

        true
    }

    pub(super) fn sync_queued_panel(&self, cx: &mut Context<Self>) {
        let (items, paused_reason, editing_id, running, cancelling) = (
            self.session.queued_prompts.clone(),
            self.session.queue_paused_reason,
            self.editing_queued_id.clone(),
            self.is_running(),
            self.session.phase == ChatPhase::Cancelling,
        );

        self.queued_panel.update(cx, |p, cx| {
            p.sync(items, paused_reason, editing_id, running, cancelling, cx);
        });
    }

    pub(super) fn sync_model_picker(&mut self, cx: &mut Context<Self>) {
        let p = partition_config_options(&self.session.config_options);

        self.mode_option_index = p.mode.and_then(|m| {
            self.session
                .config_options
                .iter()
                .position(|opt| opt.id == m.id)
        });

        let (model, extras, refreshing) = (
            p.model.cloned(),
            p.extras.into_iter().cloned().collect(),
            self.session.models_refreshing,
        );
        self.model_picker
            .update(cx, |picker, cx| picker.sync(model, extras, refreshing, cx));
    }
}
