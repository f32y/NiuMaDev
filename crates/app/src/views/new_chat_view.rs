//! Dedicated New Chat surface (`ActiveSurface::NewChat`) with a bottom composer that lets the
//! user pick a target workspace (or add a new one) before creating a workspace chat tab on submit.

use std::mem;

use gpui::{
    AnyWindowHandle, App, AppContext, ClickEvent, Context, Entity, FocusHandle, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Pixels, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, WeakEntity, Window, div, px,
};
use nmd_app_core::{ToastMessage, ToastSpec};
use nmd_base::id::{ProviderId, WorkspaceId};
use nmd_chat::provider_ops::PendingChatOptions;
use nmd_i18n::tr;
use nmd_protocol::chat::{BlobRef, ChatPhase, FileReference};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::records::WorkspaceConfig;
use nmd_ui::{ActiveTheme, Button, IconName, InsetCanvas, RenderCounter, text_el, v_flex, v_stack};

use crate::app_state::{ActiveSurface, AppState};
use crate::views::app_actions::{copy_text_with_toast, emit_err_toast, emit_toast};
use crate::views::composer_view::{ComposerEvent, ComposerSessionState, ComposerView};
use crate::views::shell_overlays::OverlayToastExt;
use crate::views::view_helpers::observe_active_theme_locale;
use crate::views::workspace_view::chat_session_host::{
    build_effective_composer_config_options, focus_handle_deferred,
    remember_prestart_thought_level, spawn_fetch_git_branch,
};
use crate::views::{INSET_MARGIN, ShellOverlayState, WorkspaceView};

const NEW_CHAT_COMPOSER_BOTTOM_INSET: f32 = 16.0;

pub(crate) struct NewChatView {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    workspace_view: WeakEntity<WorkspaceView>,
    composer: Entity<ComposerView>,
    composer_height: Pixels,
    selected_workspace_id: Option<WorkspaceId>,
    rendered_workspace_name: Option<SharedString>,
    selected_provider_id: Option<ProviderId>,
    user_overrode_provider: bool,
    pending_options: PendingChatOptions,
    last_git_cwd: Option<String>,
    active: bool,
    last_settings_revision: u64,
    last_providers_revision: u64,
    last_provider_models_refreshing: u64,
    last_store_workspace_id: Option<WorkspaceId>,
    window_handle: AnyWindowHandle,
    render_count: RenderCounter,
    _subscriptions: Vec<Subscription>,
}

impl NewChatView {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        workspace_view: WeakEntity<WorkspaceView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let provider_health_store = store.read(cx).provider_health_store().clone();

        let (
            active,
            last_settings_revision,
            last_providers_revision,
            last_provider_models_refreshing,
            last_store_workspace_id,
        ) = {
            let s = store.read(cx);

            (
                s.active_surface() == ActiveSurface::NewChat,
                s.settings_revision(),
                s.providers_revision(),
                provider_health_store.read(cx).refreshing_revision(),
                s.active_workspace_id().cloned(),
            )
        };

        let composer =
            cx.new(|cx| ComposerView::new(store.clone(), window, cx).with_workspace_picker(cx));
        let composer_height = composer.read(cx).desired_height(cx);
        let window_handle = window.window_handle();

        let store_sub = cx.observe(&store, |this, store, cx| {
            this.handle_store_update(store, cx);
        });

        let health_sub = cx.observe(&provider_health_store, |this, health, cx| {
            let rev = health.read(cx).refreshing_revision();

            if rev != this.last_provider_models_refreshing {
                this.last_provider_models_refreshing = rev;
                if this.active {
                    this.sync_composer_models_refreshing(cx);
                }
            }
        });

        let composer_sub = cx.subscribe_in(&composer, window, |this, _, event, window, cx| {
            this.handle_composer_event(event, window, cx);
        });

        let [theme_sub, locale_sub] = observe_active_theme_locale(cx, |this| this.active);

        let mut view = Self {
            store,
            overlays,
            workspace_view,
            composer,
            composer_height,
            selected_workspace_id: None,
            rendered_workspace_name: None,
            selected_provider_id: None,
            user_overrode_provider: false,
            pending_options: PendingChatOptions::default(),
            last_git_cwd: None,
            active,
            last_settings_revision,
            last_providers_revision,
            last_provider_models_refreshing,
            last_store_workspace_id,
            window_handle,
            render_count: RenderCounter::new(),
            _subscriptions: vec![store_sub, health_sub, composer_sub, theme_sub, locale_sub],
        };

        if view.active {
            view.reconcile_and_sync(true, cx);
        }

        view
    }

    pub fn composer_focus_handle(&self, cx: &App) -> FocusHandle {
        self.composer.read(cx).input_focus_handle(cx)
    }

    pub fn focus_composer(&self, window: &mut Window, cx: &mut App) {
        let handle = self.composer_focus_handle(cx);
        window.focus(&handle, cx);
    }

    pub fn schedule_focus_composer(&self, cx: &mut Context<Self>) {
        let handle = self.composer_focus_handle(cx);
        focus_handle_deferred(self.window_handle, handle, false, cx);
    }

    pub fn toggle_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.composer
            .update(cx, |c, cx| c.toggle_model_picker(window, cx))
    }

    pub fn dismiss_transient_ui(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.composer
            .update(cx, |c, cx| c.dismiss_transient_ui(window, cx))
    }

    pub fn refresh_git_branch_if_active(&mut self, cx: &mut Context<Self>) {
        if !self.active {
            return;
        }
        self.last_git_cwd = None;
        self.sync_git_branch(cx);
    }

    #[cfg(test)]
    pub(crate) fn render_count(&self) -> usize {
        self.render_count.get()
    }

    #[cfg(test)]
    pub(crate) fn composer_view(&self) -> &Entity<ComposerView> {
        &self.composer
    }

    #[cfg(test)]
    pub(crate) fn selected_workspace_id(&self) -> Option<&WorkspaceId> {
        self.selected_workspace_id.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn select_workspace_for_test(
        &mut self,
        workspace_id: WorkspaceId,
        cx: &mut Context<Self>,
    ) {
        self.handle_select_workspace(workspace_id, cx);
    }

    fn handle_store_update(&mut self, store: Entity<AppState>, cx: &mut Context<Self>) {
        let (is_active, settings_rev, providers_rev, store_ws_id) = {
            let s = store.read(cx);

            (
                s.active_surface() == ActiveSurface::NewChat,
                s.settings_revision(),
                s.providers_revision(),
                s.active_workspace_id().cloned(),
            )
        };

        let entered_new_chat = !self.active && is_active;
        let left_new_chat = self.active && !is_active;
        let store_ws_changed = store_ws_id != self.last_store_workspace_id;

        if !entered_new_chat
            && !left_new_chat
            && settings_rev == self.last_settings_revision
            && providers_rev == self.last_providers_revision
            && !store_ws_changed
        {
            return;
        }

        self.active = is_active;
        self.last_settings_revision = settings_rev;
        self.last_providers_revision = providers_rev;
        self.last_store_workspace_id = store_ws_id.clone();

        if !is_active {
            if left_new_chat {
                self.composer
                    .update(cx, |c, cx| _ = c.dismiss_transient_ui(None, cx));
            }
            return;
        }

        if !entered_new_chat
            && store_ws_changed
            && let Some(added_ws_id) = store_ws_id
            && store
                .read(cx)
                .workspaces()
                .iter()
                .any(|ws| ws.id == added_ws_id)
        {
            self.adopt_workspace(added_ws_id, cx);
        }

        let view_changed = self.reconcile_and_sync(entered_new_chat, cx);

        if entered_new_chat || view_changed {
            cx.notify();
        }
    }

    fn resolve_default_workspace_id(&self, store: &AppState) -> Option<WorkspaceId> {
        store
            .active_workspace()
            .filter(|ws| ws.workspace_type == WorkspaceType::Standard)
            .map(|ws| ws.id.clone())
            .or_else(|| store.workspaces().first().map(|ws| ws.id.clone()))
    }

    fn adopt_workspace(&mut self, workspace_id: WorkspaceId, cx: &mut Context<Self>) {
        if self.selected_workspace_id.as_ref() == Some(&workspace_id) {
            return;
        }

        self.selected_workspace_id = Some(workspace_id);
        self.composer
            .update(cx, |c, cx| c.clear_file_references(cx));
    }

    fn reconcile_and_sync(&mut self, entered_new_chat: bool, cx: &mut Context<Self>) -> bool {
        let prev_workspace_id = self.selected_workspace_id.clone();
        let prev_provider_id = self.selected_provider_id.clone();
        let has_unsent_draft = self.composer.read(cx).has_draft_content(cx);

        let (workspaces, next_workspace_name): (Vec<WorkspaceConfig>, Option<SharedString>) = {
            let store = self.store.read(cx);

            let current_valid = self
                .selected_workspace_id
                .as_ref()
                .is_some_and(|id| store.workspaces().iter().any(|ws| &ws.id == id));

            if (entered_new_chat && !has_unsent_draft) || !current_valid {
                self.selected_workspace_id = self.resolve_default_workspace_id(store);
            }

            let selected_ws = self
                .selected_workspace_id
                .as_ref()
                .and_then(|id| store.workspaces().iter().find(|ws| &ws.id == id));

            let override_valid = self.user_overrode_provider
                && self
                    .selected_provider_id
                    .as_ref()
                    .and_then(|id| store.provider_by_id(id))
                    .is_some_and(|p| p.enabled);

            if !override_valid {
                self.user_overrode_provider = false;
                self.selected_provider_id = selected_ws
                    .and_then(|ws| store.default_provider_for_workspace(ws))
                    .or_else(|| store.default_provider())
                    .map(|p| p.id.clone());
            }

            let next_name = selected_ws.map(|ws| SharedString::from(ws.name.clone()));

            (store.workspaces().to_vec(), next_name)
        };

        let name_changed = self.rendered_workspace_name != next_workspace_name;
        self.rendered_workspace_name = next_workspace_name;

        if prev_workspace_id.is_some() && prev_workspace_id != self.selected_workspace_id {
            self.composer
                .update(cx, |c, cx| c.clear_file_references(cx));
        }

        if prev_provider_id != self.selected_provider_id {
            self.pending_options = PendingChatOptions::default();
        }

        self.composer
            .update(cx, |c, cx| c.sync_workspace_picker(workspaces, cx));
        let height_changed = self.sync_composer_session(cx);
        self.sync_git_branch(cx);

        name_changed || height_changed
    }

    fn selected_workspace(&self, cx: &App) -> Option<WorkspaceConfig> {
        let id = self.selected_workspace_id.as_ref()?;

        self.store
            .read(cx)
            .workspaces()
            .iter()
            .find(|ws| &ws.id == id)
            .cloned()
    }

    fn sync_composer_models_refreshing(&mut self, cx: &mut Context<Self>) {
        let refreshing = {
            let store = self.store.read(cx);
            self.selected_provider_id
                .as_ref()
                .is_some_and(|id| store.is_provider_models_refreshing(id, cx))
        };

        self.composer
            .update(cx, |c, cx| c.set_models_refreshing(refreshing, cx));
    }

    fn sync_composer_session(&mut self, cx: &mut Context<Self>) -> bool {
        let next_state = {
            let store = self.store.read(cx);

            let workspace = self
                .selected_workspace_id
                .as_ref()
                .and_then(|id| store.workspaces().iter().find(|ws| &ws.id == id))
                .cloned();

            let provider = self
                .selected_provider_id
                .as_ref()
                .and_then(|id| store.provider_by_id(id))
                .or_else(|| {
                    workspace
                        .as_ref()
                        .and_then(|ws| store.default_provider_for_workspace(ws))
                })
                .or_else(|| store.default_provider());

            let mut state = ComposerSessionState {
                chat_id: None,
                workspace,
                phase: ChatPhase::Idle,
                ..ComposerSessionState::default()
            };

            if let Some(provider) = provider {
                state.provider_id = Some(provider.id.clone());
                state.provider_type = Some(provider.ty());
                state.models_refreshing = store.is_provider_models_refreshing(&provider.id, cx);

                state.config_options = build_effective_composer_config_options(
                    store,
                    provider,
                    &[],
                    false,
                    None,
                    None,
                    None,
                    (!self.pending_options.is_empty()).then_some(&self.pending_options),
                );
            }

            state
        };

        self.composer
            .update(cx, |c, cx| c.sync_session(next_state, cx));

        let next_height = self.composer.read(cx).desired_height(cx);

        if (f32::from(self.composer_height) - f32::from(next_height)).abs() > 0.5 {
            self.composer_height = next_height;
            true
        } else {
            false
        }
    }

    fn sync_git_branch(&mut self, cx: &mut Context<Self>) {
        let Some(workspace) = self.selected_workspace(cx) else {
            if self.last_git_cwd.take().is_some() {
                self.composer
                    .update(cx, |c, cx| c.set_workspace_git_branch(None, cx));
            }
            return;
        };

        if self.last_git_cwd.as_deref() == Some(workspace.root_path.as_str()) {
            return;
        }

        let target_cwd = workspace.root_path;
        self.last_git_cwd = Some(target_cwd.clone());
        self.composer
            .update(cx, |c, cx| c.set_workspace_git_branch(None, cx));

        let weak_self = cx.weak_entity();
        let composer = self.composer.downgrade();

        spawn_fetch_git_branch(
            &self.store,
            target_cwd.clone(),
            cx,
            move |branch, async_cx| {
                let matches = weak_self
                    .read_with(async_cx, |this, _| {
                        this.last_git_cwd.as_deref() == Some(target_cwd.as_str())
                    })
                    .unwrap_or(false);

                if matches {
                    let _ = composer.update(async_cx, |c, cx| {
                        c.set_workspace_git_branch(Some(branch), cx);
                    });
                }
            },
        );
    }

    fn handle_select_workspace(&mut self, workspace_id: WorkspaceId, cx: &mut Context<Self>) {
        if self.selected_workspace_id.as_ref() == Some(&workspace_id) {
            return;
        }
        if !self
            .store
            .read(cx)
            .workspaces()
            .iter()
            .any(|ws| ws.id == workspace_id)
        {
            return;
        }

        self.adopt_workspace(workspace_id, cx);

        if self.reconcile_and_sync(false, cx) {
            cx.notify();
        }
    }

    fn handle_select_provider(&mut self, provider_id: ProviderId, cx: &mut Context<Self>) {
        if self.selected_provider_id.as_ref() == Some(&provider_id) {
            return;
        }

        let is_valid = self
            .store
            .read(cx)
            .provider_by_id(&provider_id)
            .is_some_and(|p| p.enabled);

        if !is_valid {
            return;
        }

        self.selected_provider_id = Some(provider_id);
        self.user_overrode_provider = true;
        self.pending_options = PendingChatOptions::default();

        if self.sync_composer_session(cx) {
            cx.notify();
        }
    }

    fn handle_set_session_option(
        &mut self,
        config_id: Option<&str>,
        value: &str,
        cx: &mut Context<Self>,
    ) {
        match config_id {
            Some(config_id) => {
                if let Some(provider_id) = self.selected_provider_id.as_ref() {
                    let bridge = self.store.read(cx).runtime().clone();
                    let options = self.composer.read(cx).session_config_options();

                    remember_prestart_thought_level(
                        &bridge,
                        provider_id,
                        config_id,
                        value,
                        options,
                    );
                }

                self.pending_options
                    .set_config_option(config_id.to_string(), value.to_string());
            }
            None => self.pending_options.set_mode(value.to_string()),
        }

        if self.sync_composer_session(cx) {
            cx.notify();
        }
    }

    fn handle_submit_prompt(
        &mut self,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.selected_workspace(cx) else {
            emit_toast(
                &self.overlays,
                ToastSpec::warn(ToastMessage::CreateChatFailed, None),
                cx,
            );
            return;
        };

        let provider_id = {
            let store = self.store.read(cx);

            self.selected_provider_id
                .as_ref()
                .and_then(|id| store.provider_by_id(id))
                .or_else(|| store.default_provider_for_workspace(&workspace))
                .or_else(|| store.default_provider())
                .map(|p| p.id.clone())
        };

        let Some(provider_id) = provider_id else {
            emit_toast(
                &self.overlays,
                ToastSpec::err(ToastMessage::NoProviderConfigured, None),
                cx,
            );
            return;
        };

        let created = self.store.update(cx, |s, cx| {
            s.create_chat(Some(workspace.id.clone()), Some(provider_id), None, cx)
        });

        let summary = match created {
            Ok(summary) => summary,
            Err(err) => {
                emit_err_toast(&self.overlays, ToastMessage::CreateChatFailed, err, cx);
                return;
            }
        };

        let pending = mem::take(&mut self.pending_options);
        self.user_overrode_provider = false;

        let bridge = self.store.read(cx).runtime().clone();
        bridge.set_pending_chat_options(&summary.chat_id, pending);

        self.composer.update(cx, |c, cx| c.clear_draft(window, cx));

        if let Some(ws_view) = self.workspace_view.upgrade() {
            ws_view.update(cx, |ws, cx| {
                ws.submit_prompt_for_newly_created_chat(
                    &summary.chat_id,
                    text,
                    attachments,
                    references,
                    cx,
                );
            });
        }
    }

    fn handle_composer_event(
        &mut self,
        event: &ComposerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ComposerEvent::HeightChanged(next_height) => {
                if (f32::from(self.composer_height) - f32::from(*next_height)).abs() > 0.5 {
                    self.composer_height = *next_height;
                    cx.notify();
                }
            }
            ComposerEvent::SelectWorkspace(workspace_id) => {
                self.handle_select_workspace(workspace_id.clone(), cx);
            }
            ComposerEvent::AddWorkspace => {
                self.overlays.update(cx, |o, cx| o.open_add_workspace(cx));
            }
            ComposerEvent::SelectProvider(provider_id) => {
                self.handle_select_provider(provider_id.clone(), cx);
            }
            ComposerEvent::SetConfigOption { config_id, value } => {
                self.handle_set_session_option(Some(config_id), value, cx);
            }
            ComposerEvent::SetMode(mode_id) => {
                self.handle_set_session_option(None, mode_id, cx);
            }
            ComposerEvent::SubmitPrompt {
                text,
                attachments,
                references,
                ..
            } => {
                self.handle_submit_prompt(
                    text.clone(),
                    attachments.clone(),
                    references.clone(),
                    window,
                    cx,
                );
            }
            ComposerEvent::AttachmentError { title, detail } => {
                self.overlays.toast_warn(title.clone(), detail.clone(), cx);
            }
            ComposerEvent::OpenProviderSettings(id) => {
                self.overlays
                    .update(cx, |o, cx| o.open_provider_settings(id.clone(), cx));
            }
            ComposerEvent::CopySnippet(snippet) => {
                copy_text_with_toast(
                    &self.overlays,
                    snippet.as_ref(),
                    ToastMessage::ChatCopied,
                    None,
                    cx,
                );
            }
            ComposerEvent::OpenImageLightbox(req) => {
                self.overlays
                    .update(cx, |o, cx| o.open_image_lightbox(req.clone(), cx));
            }
            _ => {}
        }
    }
}

impl Render for NewChatView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.record();
        let theme = cx.theme();

        let empty_stage = if let Some(ws_name) = self.rendered_workspace_name.as_ref() {
            div()
                .id("new-chat-empty-stage")
                .debug_selector(|| "new-chat-empty-stage".to_string())
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .px(px(24.0))
                .on_mouse_down(MouseButton::Left, |_, window, _| {
                    window.prevent_default();
                })
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.focus_composer(window, cx);
                }))
                .child(text_el(
                    13.5,
                    theme.fg_muted,
                    tr!(cx, "chat.empty_prompt_hint", workspace = ws_name.as_ref()),
                ))
        } else {
            let overlays_add = self.overlays.clone();

            div()
                .id("new-chat-empty-stage")
                .debug_selector(|| "new-chat-empty-stage".to_string())
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .px(px(24.0))
                .child(
                    v_stack(14.0)
                        .items_center()
                        .child(text_el(
                            13.5,
                            theme.fg_muted,
                            tr!(cx, "chat.new_chat_select_workspace_hint"),
                        ))
                        .child(
                            Button::new("new-chat-add-workspace", tr!(cx, "workspace.add"))
                                .debug_selector(|| "new-chat-add-workspace".to_string())
                                .primary()
                                .icon(IconName::Folder)
                                .on_click(move |_, _, cx| {
                                    overlays_add.update(cx, |o, cx| o.open_add_workspace(cx));
                                }),
                        ),
                )
        };

        let body = v_flex()
            .debug_selector(|| "new-chat-view".to_string())
            .size_full()
            .overflow_hidden()
            .child(empty_stage)
            .child(
                div()
                    .w_full()
                    .h(self.composer_height)
                    .flex_shrink_0()
                    .mb(px(NEW_CHAT_COMPOSER_BOTTOM_INSET))
                    .child(self.composer.clone()),
            );

        div()
            .size_full()
            .pr(px(INSET_MARGIN))
            .pb(px(INSET_MARGIN))
            .bg(theme.bg_frame)
            .child(InsetCanvas::new().child(body))
    }
}
