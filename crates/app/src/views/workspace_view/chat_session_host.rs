//! Shared chat-session hosting helpers reused by `WorkspaceView` and `SideChatPane`.

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{AnyWindowHandle, App, AsyncApp, Entity, FocusHandle, SharedString, WeakEntity};
use nmd_app_core::{PromptResponseKind, ToastMessage, ToastSpec};
use nmd_base::id::{BackgroundTaskId, ChatId, ProviderId, TranscriptItemId};
use nmd_chat::provider_ops::{
    PendingChatOptions, apply_pending_option_overlay, apply_provider_model_curation_with_ops,
    build_prestart_config_options_with_ops,
};
use nmd_chat_core::async_question_request_id;
use nmd_chat_ui::{ChatView, PromptCardsPanel, PromptCardsPanelEvent};
use nmd_i18n::tr;
use nmd_protocol::chat::{
    BackgroundTask, ChatConfigOption, PermissionDecision, QuestionDecision, TranscriptItem,
    UrlDecision, ViewSlots, is_thought_level_option_id,
};
use nmd_protocol::workspace::WorkspaceGitBranch;
use nmd_storage::provider::ProviderConfig;

use crate::app_runtime::{AppRuntime, bridge_tokio};
use crate::app_state::{AppState, WindowRuntimeState};
use crate::utils::fetch_background_task_output_into_pane;
use crate::views::ShellOverlayState;
use crate::views::app_actions::emit_toast;
use crate::views::chat_stream::ChatViewHostConfig;
use crate::views::composer_view::ComposerEvent;
use crate::views::subagent_sheet::SubagentSheetEvent;

pub(crate) fn clear_panel_prompt_submitting(
    kind: PromptResponseKind,
    panel: &Entity<PromptCardsPanel>,
    request_id: &str,
    cx: &mut App,
) {
    panel.update(cx, |p, cx| match kind {
        PromptResponseKind::Permission => p.clear_permission_submitting(request_id, cx),
        PromptResponseKind::Question => p.clear_question_submitting(request_id, cx),
        PromptResponseKind::UrlElicitation => p.clear_url_submitting(request_id, cx),
    });
}

pub(crate) enum PromptResponsePayload {
    Permission(PermissionDecision),
    Question(QuestionDecision),
    Url(UrlDecision),
}

macro_rules! extract_prompt_response {
    ($ev:expr, $ty:ident) => {
        match $ev {
            $ty::RespondPermission {
                request_id,
                decision,
            } => Some((request_id.as_str(), Self::Permission(decision.clone()))),
            $ty::RespondQuestion {
                request_id,
                decision,
            } => Some((request_id.as_str(), Self::Question(decision.clone()))),
            $ty::RespondUrl {
                request_id,
                decision,
            } => Some((request_id.as_str(), Self::Url(*decision))),
            _ => None,
        }
    };
}

impl PromptResponsePayload {
    pub(crate) fn kind(&self) -> PromptResponseKind {
        match self {
            Self::Permission(_) => PromptResponseKind::Permission,
            Self::Question(_) => PromptResponseKind::Question,
            Self::Url(_) => PromptResponseKind::UrlElicitation,
        }
    }

    pub(crate) fn from_panel_event(ev: &PromptCardsPanelEvent) -> Option<(&str, Self)> {
        extract_prompt_response!(ev, PromptCardsPanelEvent)
    }

    pub(crate) fn from_composer_event(ev: &ComposerEvent) -> Option<(&str, Self)> {
        extract_prompt_response!(ev, ComposerEvent)
    }

    pub(crate) fn from_subagent_event(ev: &SubagentSheetEvent) -> Option<(&str, Self)> {
        extract_prompt_response!(ev, SubagentSheetEvent)
    }

    pub(crate) fn dispatch_in_runtime(
        self,
        bridge: &AppRuntime,
        chat_id: ChatId,
        request_id: String,
        cx: &mut App,
        on_done: impl FnOnce(Result<(), String>, &mut AsyncApp) + 'static,
    ) {
        match self {
            Self::Permission(d) => bridge.respond_permission(chat_id, request_id, d, cx, on_done),
            Self::Question(d) => bridge.respond_question(chat_id, request_id, d, cx, on_done),
            Self::Url(d) => bridge.respond_url(chat_id, request_id, d, cx, on_done),
        }
    }
}

/// Mirrors `WindowRuntimeState` fields and propagates only deltas to hosted `ChatView` entities.
#[derive(Clone, Copy)]
pub(crate) struct WindowRuntimeMirror {
    pub(crate) window_visible: bool,
    state: WindowRuntimeState,
}

impl WindowRuntimeMirror {
    pub(crate) fn from_entity(rt: &Entity<WindowRuntimeState>, cx: &App) -> Self {
        let state = *rt.read(cx);
        Self {
            window_visible: state.window_visible(),
            state,
        }
    }

    /// Updates mirrored fields from `rt` and pushes changed values to `views`.
    /// Returns `true` if `window_visible` changed.
    pub(crate) fn sync_views(
        &mut self,
        rt: WindowRuntimeState,
        views: &[Entity<ChatView>],
        cx: &mut App,
    ) -> bool {
        let prev = self.state;
        self.state = rt;
        self.window_visible = rt.window_visible();

        let vis_changed = prev.window_visible() != rt.window_visible();
        let refresh_changed = prev.display_refresh_interval() != rt.display_refresh_interval();
        let fps_changed = prev.frame_rate_limit() != rt.frame_rate_limit();

        if vis_changed || refresh_changed || fps_changed {
            for view in views {
                view.update(cx, |v, cx| {
                    if vis_changed {
                        v.set_window_visible(rt.window_visible(), cx);
                    }
                    if refresh_changed {
                        v.set_display_refresh_interval(rt.display_refresh_interval());
                    }
                    if fps_changed {
                        v.set_frame_rate_limit(rt.frame_rate_limit(), cx);
                    }
                });
            }
        }

        vis_changed
    }

    pub(crate) fn chat_view_config(
        &self,
        workspace_root: Option<SharedString>,
        render_window: AnyWindowHandle,
        auto_load_external_images: bool,
    ) -> ChatViewHostConfig {
        ChatViewHostConfig {
            workspace_root,
            image_loader: None,
            html_loader: None,
            render_window: Some(render_window),
            display_refresh_interval: self.state.display_refresh_interval(),
            frame_rate_limit: self.state.frame_rate_limit(),
            auto_load_external_images,
            window_visible: self.window_visible,
            side_chat_action_enabled: false,
            compact_subagent_mode: false,
            suppress_empty_hint: false,
        }
    }
}

pub(crate) fn resolve_chat_provider(
    store: &Entity<AppState>,
    provider_id: &ProviderId,
    cx: &App,
) -> (AppRuntime, Option<ProviderConfig>) {
    let s = store.read(cx);
    let provider = s
        .provider_by_id(provider_id)
        .or_else(|| s.default_provider())
        .cloned();
    (s.runtime().clone(), provider)
}

pub(crate) fn require_chat_provider(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    provider_id: &ProviderId,
    cx: &mut App,
) -> Option<(AppRuntime, ProviderConfig)> {
    let (bridge, provider) = resolve_chat_provider(store, provider_id, cx);

    let Some(provider) = provider else {
        emit_toast(
            overlays,
            ToastSpec::err(ToastMessage::NoProviderConfigured, None),
            cx,
        );
        return None;
    };

    Some((bridge, provider))
}

pub(crate) fn starting_provider_status_label(
    needs_start: bool,
    provider: &ProviderConfig,
    cx: &App,
) -> Option<SharedString> {
    needs_start.then(|| {
        tr!(
            cx,
            "chat.starting_provider",
            provider = provider.name.as_str()
        )
    })
}

pub(crate) fn rollback_optimistic_message(
    entry: Option<&(WeakEntity<ChatView>, TranscriptItemId)>,
    cx: &mut App,
) {
    if let Some((pane_weak, optimistic_id)) = entry {
        let _ = pane_weak.update(cx, |pane, cx| {
            pane.rollback_optimistic_user_message(optimistic_id, cx);
        });
    }
}

pub(crate) fn focus_handle_deferred(
    window_handle: AnyWindowHandle,
    focus_handle: FocusHandle,
    notify_text_input: bool,
    cx: &mut App,
) {
    cx.defer(move |cx| {
        let _ = window_handle.update(cx, |_, window, cx| {
            if notify_text_input {
                window.notify_text_input_changed(&focus_handle);
            }
            window.focus(&focus_handle, cx);
        });
    });
}

pub(crate) fn reopen_async_question_in_runtime(
    store: &Entity<AppState>,
    chat_id: ChatId,
    message_id: &str,
    cx: &mut App,
    on_done: impl FnOnce(Result<String, String>, &mut AsyncApp) + 'static,
) {
    let target_msg = message_id.to_string();
    let request_id = async_question_request_id(&target_msg);
    let runtime = store.read(cx).runtime().clone();

    runtime.reopen_async_question(chat_id, target_msg, cx, move |res, async_cx| {
        on_done(res.map(|()| request_id), async_cx);
    });
}

pub(crate) fn sync_prompt_cards_from_slots(
    panel: &Entity<PromptCardsPanel>,
    slots: &ViewSlots,
    cx: &mut App,
) {
    let permissions = slots.pending_permissions.clone();
    let questions = slots.pending_questions.clone().unwrap_or_default();
    let urls = slots.pending_url_elicitations.clone().unwrap_or_default();
    panel.update(cx, |panel, cx| panel.sync(permissions, questions, urls, cx));
}

/// Resolves a background task snapshot from `pane`'s live slots or transcript items.
pub(crate) fn find_background_task_in_chat_view(
    pane: &ChatView,
    task_id: &BackgroundTaskId,
) -> Option<BackgroundTask> {
    pane.slots()
        .background_tasks
        .as_deref()
        .and_then(|list| list.iter().find(|t| t.task_id == *task_id).cloned())
        .or_else(|| {
            pane.items().iter().rev().find_map(|item| match item {
                TranscriptItem::BackgroundTask(bt) if bt.task_id == *task_id => {
                    Some(bt.to_background_task())
                }
                _ => None,
            })
        })
}

/// Builds curated live or pre-start composer config options and overlays any pending selections.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_effective_composer_config_options(
    store: &AppState,
    provider: &ProviderConfig,
    slot_options: &[ChatConfigOption],
    is_live: bool,
    last_mode_id: Option<&str>,
    last_model_id: Option<&str>,
    last_thought_level: Option<&str>,
    pending_options: Option<&PendingChatOptions>,
) -> Vec<ChatConfigOption> {
    let bridge = store.runtime();
    let discovered = store.provider_models(&provider.id);

    let mut effective = if let Some(harness) = bridge.harnesses().get(provider.ty()) {
        let config_ops = harness.config_ops();

        if !slot_options.is_empty() {
            if is_live {
                bridge.cache_provider_option_template(&provider.id, slot_options);
            }

            apply_provider_model_curation_with_ops(
                slot_options.to_vec(),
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
                last_mode_id,
                last_model_id,
                last_thought_level,
                config_ops,
            )
        }
    } else {
        slot_options.to_vec()
    };

    if let Some(pending) = pending_options {
        effective =
            apply_pending_option_overlay(&effective, pending, provider, discovered, |model| {
                bridge
                    .chat_runtime_ref()
                    .thought_level_memory()
                    .lock()
                    .peek(&provider.id, model)
            });
    }

    effective
}

/// Persists a pre-start thought-level selection into runtime memory keyed by `(provider_id, model)`.
pub(crate) fn remember_prestart_thought_level(
    bridge: &AppRuntime,
    provider_id: &ProviderId,
    config_id: &str,
    value: &str,
    current_options: &[ChatConfigOption],
) {
    let is_thought = is_thought_level_option_id(config_id)
        || current_options
            .iter()
            .any(|o| o.id.eq_ignore_ascii_case(config_id) && o.is_thought_level());

    if is_thought
        && let Some(model) = current_options
            .iter()
            .find(|o| o.is_model())
            .map(|o| o.current_value.trim().to_string())
            .filter(|v| !v.is_empty())
    {
        bridge
            .chat_runtime_ref()
            .thought_level_memory()
            .lock()
            .set(provider_id, &model, value);
    }
}

/// Resolves the Git branch for `cwd` off the main thread via Tokio and invokes `on_branch` on
/// the foreground executor if resolved.
pub(crate) fn spawn_fetch_git_branch(
    store: &Entity<AppState>,
    cwd: String,
    cx: &mut App,
    on_branch: impl FnOnce(WorkspaceGitBranch, &mut AsyncApp) + 'static,
) {
    let rt = Arc::clone(store.read(cx).runtime().chat_runtime_ref());
    let dir = PathBuf::from(cwd);

    bridge_tokio(
        cx,
        async move { rt.git_branch().get_branch(&dir).await },
        Result::ok,
        move |branch, async_cx| {
            if let Some(branch) = branch {
                on_branch(branch, async_cx);
            }
        },
    );
}

/// Fetches inline background-task output directly into the emitting `ChatView` entity.
pub(crate) fn load_background_task_output_for_view(
    bridge: &AppRuntime,
    chat_id: ChatId,
    pane: &Entity<ChatView>,
    task_id: BackgroundTaskId,
    cx: &mut App,
) {
    let maybe_task = find_background_task_in_chat_view(pane.read(cx), &task_id);

    if let Some(task) = maybe_task {
        fetch_background_task_output_into_pane(
            bridge,
            chat_id,
            task,
            pane.downgrade(),
            task_id,
            cx,
        );
    } else {
        pane.update(cx, |view, cx| {
            view.set_background_task_output(task_id, None, cx);
        });
    }
}
