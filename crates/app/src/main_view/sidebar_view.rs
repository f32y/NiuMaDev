//! Workspace-grouped sidebar pane with `+ New Chat`, collapsible `Workspaces`
//! section header, drag-and-drop workspace & conversation reordering, `NewTabMenu`,
//! full workspace & conversation context menus, inline renaming, and Settings footer.

use std::cell::Cell;
use std::path::Path;
use std::time::Duration;

use gpui::{
    Anchor, AnimationExt, AnimationPhase, AnyElement, AppContext, Bounds, ClipboardItem, Context,
    DispatchPhase, Entity, Focusable, FontWeight, HitboxBehavior, Hsla, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseExitEvent, MouseMoveEvent,
    ParentElement, Pixels, Point, Render, ScrollHandle, SharedString, SpringAnimation,
    SpringConfig, StatefulInteractiveElement, Styled, Subscription, Task, Window, canvas, div,
    hsla, linear_color_stop, linear_gradient, point, px, svg,
};
use nmd_chat_ui::{
    AgentStatusIcon, AgentVisualStatus, ProviderIcon, ProviderLogo, resolve_agent_visual_status,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::ChatPhase;
use nmd_protocol::id::{ChatId, ProviderId, TerminalId, TerminalProfileId, WorkspaceId};
use nmd_protocol::workspace::WorkspaceConfig;
use nmd_terminal::find_terminal_profile;
use nmd_terminal_ui::terminal_profile_icon;
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, AnimatedPresence, Badge, CollapsibleReveal, ContextMenu,
    ContextMenuItem, Icon, IconButton, IconName, MenuTrigger, OverlayMotion, Scrollbar,
    TerminalCaretIndicator, TextInputEvent, TextInputView, Theme, ToastTone, UiSize, UiTone,
    blend_hsla, hex_hsla, render_rotating_chevron, tooltip_text,
};

use super::ShellOverlayState;
use crate::app_store::{
    ActiveSurface, AppStore, ChatSummary, SidebarProviderSummary, SidebarSlice,
    TerminalRuntimeState, TerminalSummary, WorkspaceTabRef, display_chat_title,
    format_relative_time, is_chat_busy, next_relative_time_refresh_delay_ms,
};
use crate::runtime_bridge::now_ms;

#[derive(Clone, Debug)]
struct DraggedWorkspace {
    workspace_id: WorkspaceId,
    name: String,
    index: usize,
}

struct DraggedWorkspacePreview {
    name: String,
    cursor_offset: Point<Pixels>,
}

impl Render for DraggedWorkspacePreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        let pill = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.accent_border)
            .bg(theme.bg_popover)
            .shadow(theme.shadow_popover.clone())
            .child(
                Icon::new(IconName::Folder)
                    .size(px(14.0))
                    .color(theme.fg_muted),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_primary)
                    .child(self.name.clone()),
            );

        div()
            .pl(self.cursor_offset.x + px(12.0))
            .pt(self.cursor_offset.y + px(8.0))
            .child(pill)
    }
}

#[derive(Clone, Debug)]
enum DraggedTabIcon {
    Chat {
        provider_logo: Option<ProviderLogo>,
        provider_accent: Option<String>,
    },
    Terminal(IconName),
}

#[derive(Clone, Debug)]
struct DraggedWorkspaceTab {
    tab: WorkspaceTabRef,
    workspace_id: WorkspaceId,
    title: String,
    icon: DraggedTabIcon,
    index: usize,
}

struct DraggedTabPreview {
    title: String,
    icon: DraggedTabIcon,
    cursor_offset: Point<Pixels>,
}

impl Render for DraggedTabPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        let leading_icon = match &self.icon {
            DraggedTabIcon::Chat {
                provider_logo,
                provider_accent,
            } => ProviderIcon::new(*provider_logo)
                .size(px(13.0))
                .color(theme.fg_secondary)
                .accent_css(provider_accent.as_deref())
                .into_any_element(),
            DraggedTabIcon::Terminal(icon_name) => Icon::new(*icon_name)
                .size(px(13.0))
                .color(theme.fg_secondary)
                .into_any_element(),
        };

        let pill = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .max_w(px(220.0))
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.accent_border)
            .bg(theme.bg_popover)
            .shadow(theme.shadow_popover.clone())
            .child(leading_icon)
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_primary)
                    .child(self.title.clone()),
            );

        div()
            .pl(self.cursor_offset.x + px(12.0))
            .pt(self.cursor_offset.y + px(8.0))
            .child(pill)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SidebarInlineEdit {
    Chat(ChatId),
    Terminal(TerminalId),
    Workspace(WorkspaceId),
}

#[derive(Clone, Copy, Debug)]
enum SidebarMenuAnchor {
    Cursor(Point<Pixels>),
    Button(Bounds<Pixels>),
}

#[derive(Clone, Debug)]
enum SidebarContextMenu {
    Chat {
        chat_id: ChatId,
        display_title: String,
        hibernated: bool,
        anchor: SidebarMenuAnchor,
    },
    Terminal {
        terminal_id: TerminalId,
        display_title: String,
        hibernated: bool,
        anchor: SidebarMenuAnchor,
    },
    Workspace {
        workspace_id: WorkspaceId,
        name: String,
        root_path: String,
        anchor: SidebarMenuAnchor,
    },
    NewTab {
        workspace_id: WorkspaceId,
        anchor: SidebarMenuAnchor,
    },
}

struct SidebarRowPalette {
    hover_surface: Hsla,
    selected_surface: Hsla,
    selected_border: Hsla,
    action_hover_bg: Hsla,
}

fn sidebar_row_palette(theme: &Theme) -> SidebarRowPalette {
    if theme.is_dark() {
        SidebarRowPalette {
            hover_surface: blend_hsla(theme.bg_frame, hex_hsla(0xffffff), 0.048),
            selected_surface: blend_hsla(theme.bg_frame, hex_hsla(0xffffff), 0.085),
            selected_border: hsla(0.0, 0.0, 1.0, 0.065),
            action_hover_bg: hsla(0.0, 0.0, 1.0, 0.10),
        }
    } else {
        SidebarRowPalette {
            hover_surface: blend_hsla(theme.bg_frame, theme.fg_primary, 0.042),
            selected_surface: blend_hsla(theme.bg_frame, theme.fg_primary, 0.065),
            selected_border: theme.fg_primary.opacity(0.055),
            action_hover_bg: theme.fg_primary.opacity(0.08),
        }
    }
}

const WORKSPACES_SECTION_KEY: &str = "workspaces-section";

/// Left inset applied to workspace tab rows so the row background pill starts just
/// before the indented title (8px folder padding + 16px folder icon + 6px gap = 30px
/// title origin, split into 20px body indent + 1px border + 9px inner padding).
const WORKSPACE_TAB_BODY_INDENT: f32 = 20.0;

/// Critically damped spring curve for the Workspaces header `+` button hover fade-in/fade-out.
const WORKSPACES_ADD_FADE_SPRING: SpringConfig = SpringConfig::new(780.0, 56.0, 1.0);

fn workspaces_section_key() -> SharedString {
    SharedString::new_static(WORKSPACES_SECTION_KEY)
}

fn workspace_disclosure_key(workspace_id: &WorkspaceId) -> SharedString {
    SharedString::from(format!("ws:{}", workspace_id.as_str()))
}

pub(crate) struct SidebarView {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    last_slice: SidebarSlice,
    scroll_handle: ScrollHandle,
    disclosures: AnimatedDisclosureSet,
    editing_target: Option<SidebarInlineEdit>,
    rename_input: Entity<TextInputView>,
    context_menu: AnimatedPresence<SidebarContextMenu>,
    workspaces_header_hovered: bool,
    mouse_exited_window: bool,
    window_visible: bool,
    relative_time_task: Option<Task<()>>,
    render_count: Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

impl SidebarView {
    pub fn new(
        store: Entity<AppStore>,
        overlays: Entity<ShellOverlayState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let last_slice = store.read(cx).sidebar_slice();

        let rename_input = cx.new(|cx| {
            TextInputView::new(cx)
                .inline()
                .placeholder(tr!(cx, "chat.title_placeholder"))
        });

        let rename_focus = rename_input.read(cx).focus_handle(cx);

        let store_sub = cx.observe(&store, |this, store, cx| {
            let next = store.read(cx).sidebar_slice();

            if this.last_slice != next {
                this.sync_workspace_disclosures(&next, cx);

                match &this.editing_target {
                    Some(SidebarInlineEdit::Chat(chat_id))
                        if !next.chats.iter().any(|chat| &chat.chat_id == chat_id) =>
                    {
                        this.editing_target = None;
                    }
                    Some(SidebarInlineEdit::Terminal(terminal_id))
                        if !next
                            .terminals
                            .iter()
                            .any(|term| &term.id == terminal_id && term.is_workspace_tab()) =>
                    {
                        this.editing_target = None;
                    }
                    Some(SidebarInlineEdit::Workspace(ws_id))
                        if !next.workspaces.iter().any(|ws| &ws.id == ws_id) =>
                    {
                        this.editing_target = None;
                    }
                    _ => {}
                }

                this.last_slice = next;

                this.sync_relative_time_timer(cx);

                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        let rename_sub = cx.subscribe_in(
            &rename_input,
            window,
            |this, input, event, window, cx| match event {
                TextInputEvent::Submit(_) => {
                    let value = input.read(cx).text().to_string();

                    this.commit_inline_rename(value, window, cx);
                }
                TextInputEvent::Escape => {
                    this.cancel_rename(window, cx);
                }
                TextInputEvent::Changed(_) => {}
            },
        );

        let rename_blur_sub = cx.on_blur(&rename_focus, window, |this, window, cx| {
            this.cancel_rename(window, cx);
        });

        let window_visible = store.read(cx).is_window_visible();

        let mut disclosures = AnimatedDisclosureSet::default_open();

        for ws_id in &last_slice.collapsed_workspaces {
            disclosures.close_immediately(&workspace_disclosure_key(ws_id));
        }

        let mut view = Self {
            store,
            overlays,
            last_slice,
            scroll_handle: ScrollHandle::new(),
            disclosures,
            editing_target: None,
            rename_input,
            context_menu: AnimatedPresence::closed(),
            workspaces_header_hovered: false,
            mouse_exited_window: false,
            window_visible,
            relative_time_task: None,
            render_count: Cell::new(0),
            _subscriptions: vec![
                store_sub,
                theme_sub,
                locale_sub,
                rename_sub,
                rename_blur_sub,
            ],
        };

        view.sync_relative_time_timer(cx);

        view
    }

    fn sync_workspace_disclosures(&mut self, next: &SidebarSlice, cx: &mut Context<Self>) {
        let prev_collapsed = &self.last_slice.collapsed_workspaces;
        let next_collapsed = &next.collapsed_workspaces;

        for ws_id in next_collapsed {
            if !prev_collapsed.iter().any(|id| id == ws_id)
                && next.workspaces.iter().any(|ws| &ws.id == ws_id)
            {
                self.disclosures.close(
                    workspace_disclosure_key(ws_id),
                    |this| &mut this.disclosures,
                    |_, _, _| {},
                    cx,
                );

                // Cancel inline rename for rows hidden inside a collapsing workspace so focus
                // cannot stay trapped inside a clipped or unmounted subtree.
                let editing_child_in_collapsed_ws = match &self.editing_target {
                    Some(SidebarInlineEdit::Chat(chat_id)) => next
                        .chats
                        .iter()
                        .any(|chat| &chat.chat_id == chat_id && &chat.workspace_id == ws_id),
                    Some(SidebarInlineEdit::Terminal(terminal_id)) => next
                        .terminals
                        .iter()
                        .any(|term| &term.id == terminal_id && &term.workspace_id == ws_id),
                    Some(SidebarInlineEdit::Workspace(_)) | None => false,
                };

                if editing_child_in_collapsed_ws {
                    self.editing_target = None;
                }
            }
        }

        for ws_id in prev_collapsed {
            if !next_collapsed.iter().any(|id| id == ws_id)
                && next.workspaces.iter().any(|ws| &ws.id == ws_id)
            {
                self.disclosures.open(
                    workspace_disclosure_key(ws_id),
                    |this| &mut this.disclosures,
                    |_, _, _| {},
                    cx,
                );
            }
        }

        self.disclosures.retain(|key| {
            key.as_ref() == WORKSPACES_SECTION_KEY
                || key
                    .as_ref()
                    .strip_prefix("ws:")
                    .is_some_and(|raw_id| next.workspaces.iter().any(|ws| ws.id.as_str() == raw_id))
        });
    }

    pub(crate) fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.window_visible == visible {
            return;
        }

        self.window_visible = visible;

        if !visible {
            self.workspaces_header_hovered = false;
            self.mouse_exited_window = false;
        }

        self.sync_relative_time_timer(cx);

        if visible {
            cx.notify();
        }
    }

    fn set_workspaces_header_hovered(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if self.workspaces_header_hovered == hovered {
            return;
        }

        self.workspaces_header_hovered = hovered;

        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn is_workspaces_header_hovered(&self) -> bool {
        self.workspaces_header_hovered
    }

    /// Schedules a single wakeup at the earliest relative-time bucket rollover across visible
    /// sidebar rows so timestamps (`now -> 1m -> ... -> 1h`) stay current without polling.
    fn sync_relative_time_timer(&mut self, cx: &mut Context<Self>) {
        self.relative_time_task = None;

        if !self.window_visible || self.is_workspaces_section_collapsed() {
            return;
        }

        let current_ms = now_ms();
        let collapsed = &self.last_slice.collapsed_workspaces;

        let chat_delays = self
            .last_slice
            .chats
            .iter()
            .filter(|chat| !chat.hibernated && !collapsed.iter().any(|id| id == &chat.workspace_id))
            .map(|chat| next_relative_time_refresh_delay_ms(chat.updated_at_ms, current_ms));

        let terminal_delays = self
            .last_slice
            .terminals
            .iter()
            .filter(|term| !term.hibernated && !collapsed.iter().any(|id| id == &term.workspace_id))
            .map(|term| next_relative_time_refresh_delay_ms(term.updated_at_ms, current_ms));

        let Some(delay_ms) = chat_delays.chain(terminal_delays).min() else {
            return;
        };

        self.relative_time_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(delay_ms))
                .await;

            let _ = this.update(cx, |this, cx| {
                this.relative_time_task = None;

                if !this.window_visible {
                    return;
                }

                this.sync_relative_time_timer(cx);

                cx.notify();
            });
        }));
    }

    #[cfg(test)]
    pub(crate) fn render_count(&self) -> usize {
        self.render_count.get()
    }

    #[cfg(test)]
    pub(crate) fn rename_input(&self) -> &Entity<TextInputView> {
        &self.rename_input
    }

    pub(crate) fn is_renaming(&self) -> bool {
        self.editing_target.is_some()
    }

    #[cfg(test)]
    pub(crate) fn is_renaming_workspace(&self) -> bool {
        matches!(self.editing_target, Some(SidebarInlineEdit::Workspace(_)))
    }

    pub(crate) fn is_workspaces_section_collapsed(&self) -> bool {
        !self.disclosures.is_open(&workspaces_section_key())
    }

    #[cfg(test)]
    pub(crate) fn is_context_menu_open(&self) -> bool {
        self.context_menu.is_open()
    }

    #[cfg(test)]
    pub(crate) fn context_menu_open_epoch(&self) -> u64 {
        self.context_menu.open_epoch()
    }

    #[cfg(test)]
    pub(crate) fn test_open_chat_menu_id(&self) -> Option<ChatId> {
        self.open_chat_menu_id().cloned()
    }

    #[cfg(test)]
    pub(crate) fn test_open_workspace_menu_id(&self) -> Option<WorkspaceId> {
        self.open_workspace_menu_id().cloned()
    }

    #[cfg(test)]
    pub(crate) fn test_open_new_tab_menu_id(&self) -> Option<WorkspaceId> {
        self.open_new_tab_menu_id().cloned()
    }

    fn open_workspace_menu_id(&self) -> Option<&WorkspaceId> {
        let (menu, is_open) = self.context_menu.current()?;

        if !is_open {
            return None;
        }

        match menu {
            SidebarContextMenu::Workspace { workspace_id, .. } => Some(workspace_id),
            SidebarContextMenu::Chat { .. }
            | SidebarContextMenu::Terminal { .. }
            | SidebarContextMenu::NewTab { .. } => None,
        }
    }

    fn open_new_tab_menu_id(&self) -> Option<&WorkspaceId> {
        let (menu, is_open) = self.context_menu.current()?;

        if !is_open {
            return None;
        }

        match menu {
            SidebarContextMenu::NewTab { workspace_id, .. } => Some(workspace_id),
            SidebarContextMenu::Chat { .. }
            | SidebarContextMenu::Terminal { .. }
            | SidebarContextMenu::Workspace { .. } => None,
        }
    }

    fn open_chat_menu_id(&self) -> Option<&ChatId> {
        let (menu, is_open) = self.context_menu.current()?;

        if !is_open {
            return None;
        }

        match menu {
            SidebarContextMenu::Chat { chat_id, .. } => Some(chat_id),
            SidebarContextMenu::Terminal { .. }
            | SidebarContextMenu::Workspace { .. }
            | SidebarContextMenu::NewTab { .. } => None,
        }
    }

    fn open_terminal_menu_id(&self) -> Option<&TerminalId> {
        let (menu, is_open) = self.context_menu.current()?;

        if !is_open {
            return None;
        }

        match menu {
            SidebarContextMenu::Terminal { terminal_id, .. } => Some(terminal_id),
            SidebarContextMenu::Chat { .. }
            | SidebarContextMenu::Workspace { .. }
            | SidebarContextMenu::NewTab { .. } => None,
        }
    }

    fn provider_meta(&self, provider_id: &ProviderId) -> Option<&SidebarProviderSummary> {
        self.last_slice
            .providers
            .iter()
            .find(|provider| &provider.id == provider_id)
    }

    fn start_rename(
        &mut self,
        chat_id: ChatId,
        current_title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |this| &mut this.context_menu,
            cx,
        );

        self.editing_target = Some(SidebarInlineEdit::Chat(chat_id));

        let title = current_title.to_string();
        let placeholder = tr!(cx, "chat.title_placeholder");

        self.rename_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, cx);
            input.set_text(title, window, cx);
            input.select_all_text(window, cx);

            let handle = input.focus_handle(cx);

            window.focus(&handle, cx);
        });

        cx.notify();
    }

    fn start_terminal_rename(
        &mut self,
        terminal_id: TerminalId,
        current_title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |this| &mut this.context_menu,
            cx,
        );

        self.editing_target = Some(SidebarInlineEdit::Terminal(terminal_id));

        let title = current_title.to_string();
        let placeholder = tr!(cx, "terminal.title_placeholder");

        self.rename_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, cx);
            input.set_text(title, window, cx);
            input.select_all_text(window, cx);

            let handle = input.focus_handle(cx);

            window.focus(&handle, cx);
        });

        cx.notify();
    }

    fn start_workspace_rename(
        &mut self,
        workspace_id: WorkspaceId,
        current_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |this| &mut this.context_menu,
            cx,
        );

        self.editing_target = Some(SidebarInlineEdit::Workspace(workspace_id));

        let name = current_name.to_string();
        let placeholder = tr!(cx, "workspace.name_placeholder");

        self.rename_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, cx);
            input.set_text(name, window, cx);
            input.select_all_text(window, cx);

            let handle = input.focus_handle(cx);

            window.focus(&handle, cx);
        });

        cx.notify();
    }

    fn commit_inline_rename(&mut self, value: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.editing_target.take() else {
            return;
        };

        if self
            .rename_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
        {
            window.blur(cx);
        }

        let trimmed = value.trim().to_string();

        match target {
            SidebarInlineEdit::Terminal(terminal_id) => {
                // Submitting an empty custom title restores automatic shell/OSC title updates.
                let raw = (!trimmed.is_empty()).then_some(trimmed.as_str());

                let result = self
                    .store
                    .update(cx, |store, cx| store.rename_terminal(&terminal_id, raw, cx));

                if let Err(err) = result {
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            "Rename failed",
                            Some(err.to_string().into()),
                            cx,
                        );
                    });
                }
            }
            SidebarInlineEdit::Chat(chat_id) => {
                // Submitting an empty custom title restores automatic harness title updates.
                let raw = (!trimmed.is_empty()).then_some(trimmed.as_str());

                let result = self
                    .store
                    .update(cx, |store, cx| store.rename_chat(&chat_id, raw, cx));

                if let Err(err) = result {
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            "Rename failed",
                            Some(err.to_string().into()),
                            cx,
                        );
                    });
                }
            }
            SidebarInlineEdit::Workspace(workspace_id) if !trimmed.is_empty() => {
                let existing = self
                    .store
                    .read(cx)
                    .workspaces()
                    .iter()
                    .find(|ws| ws.id == workspace_id)
                    .cloned();

                if let Some(mut workspace) = existing {
                    workspace.name = trimmed;

                    let result = self
                        .store
                        .update(cx, |store, cx| store.update_workspace(workspace, cx));

                    if let Err(err) = result {
                        self.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                "Rename failed",
                                Some(err.to_string().into()),
                                cx,
                            );
                        });
                    }
                }
            }
            SidebarInlineEdit::Workspace(_) => {}
        }

        cx.notify();
    }

    fn cancel_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing_target.take().is_some() {
            if self
                .rename_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            {
                window.blur(cx);
            }

            cx.notify();
        }
    }

    fn create_chat_or_prompt_workspace(
        &self,
        workspace_id: Option<WorkspaceId>,
        provider_id: Option<ProviderId>,
        cx: &mut Context<Self>,
    ) {
        if self.store.read(cx).workspaces().is_empty() {
            self.overlays.update(cx, |overlays, cx| {
                overlays.open_add_workspace(cx);
            });

            return;
        }

        let result = self.store.update(cx, |store, cx| {
            store.create_chat(workspace_id, provider_id, None, cx)
        });

        if let Err(err) = result {
            self.overlays.update(cx, |overlays, cx| {
                overlays.push_toast(
                    ToastTone::Error,
                    "Failed to create conversation",
                    Some(err.to_string().into()),
                    cx,
                );
            });
        }
    }

    fn create_terminal_or_prompt_workspace(
        &self,
        workspace_id: Option<WorkspaceId>,
        profile_id: Option<TerminalProfileId>,
        cx: &mut Context<Self>,
    ) {
        if self.store.read(cx).workspaces().is_empty() {
            self.overlays.update(cx, |overlays, cx| {
                overlays.open_add_workspace(cx);
            });

            return;
        }

        let result = self.store.update(cx, |store, cx| {
            store.create_terminal_tab(workspace_id, profile_id, None, cx)
        });

        if let Err(err) = result {
            self.overlays.update(cx, |overlays, cx| {
                overlays.push_toast(
                    ToastTone::Error,
                    tr!(cx, "terminal.create_failed"),
                    Some(err.to_string().into()),
                    cx,
                );
            });
        }
    }

    fn request_hibernate_or_resume_terminal(
        &self,
        terminal_id: TerminalId,
        display_title: String,
        is_hibernated: bool,
        cx: &mut Context<Self>,
    ) {
        if is_hibernated {
            self.store.update(cx, |store, cx| {
                store.resume_terminal(&terminal_id, cx);
            });

            return;
        }

        self.overlays.update(cx, |overlays, cx| {
            overlays.confirm_hibernate_terminal(terminal_id, display_title, cx);
        });
    }

    fn request_close_terminal(
        &self,
        terminal_id: TerminalId,
        display_title: String,
        cx: &mut Context<Self>,
    ) {
        let (is_busy, confirm_pref) = {
            let store = self.store.read(cx);

            let busy = store
                .terminal_by_id(&terminal_id)
                .is_some_and(|term| term.busy && !term.hibernated);

            (busy, store.preferences().confirm_before_close_tab)
        };

        if is_busy || confirm_pref {
            self.overlays.update(cx, |overlays, cx| {
                overlays.confirm_close_terminal(terminal_id, display_title, is_busy, cx);
            });

            return;
        }

        let result = self
            .store
            .update(cx, |store, cx| store.close_terminal_tab(&terminal_id, cx));

        if let Err(err) = result {
            self.overlays.update(cx, |overlays, cx| {
                overlays.push_toast(
                    ToastTone::Error,
                    "Close failed",
                    Some(err.to_string().into()),
                    cx,
                );
            });
        }
    }

    fn request_hibernate_or_resume_chat(
        &self,
        chat_id: ChatId,
        display_title: String,
        is_hibernated: bool,
        cx: &mut Context<Self>,
    ) {
        if is_hibernated {
            self.store.update(cx, |store, cx| {
                store.resume_chat(&chat_id, cx);
            });

            return;
        }

        if self.store.read(cx).is_chat_id_busy(&chat_id) {
            self.overlays.update(cx, |overlays, cx| {
                overlays.confirm_hibernate_chat(chat_id, display_title, cx);
            });

            return;
        }

        self.store.update(cx, |store, cx| {
            store.hibernate_chat(&chat_id, cx);
        });
    }

    fn request_archive_chat(&self, chat_id: ChatId, display_title: String, cx: &mut Context<Self>) {
        if self.store.read(cx).is_chat_id_busy(&chat_id) {
            self.overlays.update(cx, |overlays, cx| {
                overlays.confirm_archive_chat(chat_id, display_title, cx);
            });

            return;
        }

        let result = self
            .store
            .update(cx, |store, cx| store.archive_chat(&chat_id, cx));

        match result {
            Ok(()) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(cx, "chat.archived_toast"),
                        None,
                        cx,
                    );
                });
            }
            Err(err) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        "Archive failed",
                        Some(err.to_string().into()),
                        cx,
                    );
                });
            }
        }
    }

    fn request_close_chat(&self, chat_id: ChatId, display_title: String, cx: &mut Context<Self>) {
        let (is_busy, confirm_pref) = {
            let store = self.store.read(cx);

            (
                store.is_chat_id_busy(&chat_id),
                store.preferences().confirm_before_close_tab,
            )
        };

        if is_busy || confirm_pref {
            self.overlays.update(cx, |overlays, cx| {
                overlays.confirm_close_chat(chat_id, display_title, is_busy, cx);
            });

            return;
        }

        let result = self
            .store
            .update(cx, |store, cx| store.close_chat_tab(&chat_id, cx));

        if let Err(err) = result {
            self.overlays.update(cx, |overlays, cx| {
                overlays.push_toast(
                    ToastTone::Error,
                    "Close failed",
                    Some(err.to_string().into()),
                    cx,
                );
            });
        }
    }

    fn request_hibernate_workspace_chats(
        &self,
        workspace_id: WorkspaceId,
        name: String,
        cx: &mut Context<Self>,
    ) {
        let (non_hibernated, busy_count) = {
            let store = self.store.read(cx);

            (
                store.non_hibernated_tab_count_in_workspace(&workspace_id),
                store.busy_tab_count_in_workspace(&workspace_id),
            )
        };

        if non_hibernated == 0 {
            return;
        }

        if busy_count > 0 {
            self.overlays.update(cx, |overlays, cx| {
                overlays.confirm_hibernate_workspace_chats(workspace_id, name, busy_count, cx);
            });

            return;
        }

        let count = self.store.update(cx, |store, cx| {
            store.hibernate_workspace_chats(&workspace_id, cx)
        });

        if count > 0 {
            self.overlays.update(cx, |overlays, cx| {
                overlays.push_toast(
                    ToastTone::Success,
                    tr!(cx, "workspace.hibernated_all_toast", count = count),
                    None,
                    cx,
                );
            });
        }
    }

    fn request_close_workspace_tabs(
        &self,
        workspace_id: WorkspaceId,
        name: String,
        cx: &mut Context<Self>,
    ) {
        let (tab_count, busy_count, confirm_pref) = {
            let store = self.store.read(cx);

            (
                store.open_tab_count_in_workspace(&workspace_id),
                store.busy_tab_count_in_workspace(&workspace_id),
                store.preferences().confirm_before_close_tab,
            )
        };

        if tab_count == 0 {
            return;
        }

        if busy_count > 0 || confirm_pref {
            self.overlays.update(cx, |overlays, cx| {
                overlays.confirm_close_workspace_tabs(
                    workspace_id,
                    name,
                    tab_count,
                    busy_count,
                    cx,
                );
            });

            return;
        }

        let result = self.store.update(cx, |store, cx| {
            store.close_workspace_tabs(&workspace_id, cx)
        });

        match result {
            Ok(count) if count > 0 => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(cx, "workspace.closed_all_toast", count = count),
                        None,
                        cx,
                    );
                });
            }
            Ok(_) => {}
            Err(err) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        "Close failed",
                        Some(err.to_string().into()),
                        cx,
                    );
                });
            }
        }
    }

    fn render_workspaces_section_header(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let section_group = SharedString::new_static("sidebar-workspaces-section");
        let section_open = self.disclosures.is_open(&workspaces_section_key());
        let show_add_workspace = self.workspaces_header_hovered;
        let overlays_add_ws = self.overlays.clone();
        let add_workspace_tooltip = tr!(cx, "workspace.add");
        let add_button_size = UiSize::Xs.height();
        let section_fg = theme.fg_primary.opacity(0.50);
        let section_hover_fg = theme.fg_secondary;

        let mut chevron_wrap = div()
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .group_hover(section_group.clone(), |style| style.opacity(1.0))
            .child(render_rotating_chevron(
                "sidebar-workspaces-chevron",
                section_open,
                px(12.0),
                section_fg,
            ));

        if section_open {
            chevron_wrap = chevron_wrap.opacity(0.0);
        }

        let add_workspace_slot = div()
            .flex()
            .items_center()
            .justify_center()
            .size(add_button_size)
            .flex_shrink_0()
            .with_spring(
                "sidebar-add-workspace-fade",
                SpringAnimation::new(WORKSPACES_ADD_FADE_SPRING)
                    .to(show_add_workspace)
                    .with_epsilon(0.01),
                move |slot, phase: AnimationPhase| {
                    let alpha = phase.0.clamp(0.0, 1.0);

                    if !show_add_workspace && alpha <= 0.01 {
                        return slot;
                    }

                    slot.child(
                        div()
                            .debug_selector(|| "sidebar-add-workspace".to_string())
                            .opacity(alpha)
                            .child(
                                IconButton::new("sidebar-add-workspace", IconName::Plus)
                                    .size(UiSize::Xs)
                                    .ghost()
                                    .tooltip(tooltip_text(add_workspace_tooltip))
                                    .on_click(move |_event, _window, cx| {
                                        overlays_add_ws.update(cx, |overlays, cx| {
                                            overlays.open_add_workspace(cx);
                                        });
                                    }),
                            ),
                    )
                },
            );

        let entity_hover_sync = cx.entity().clone();

        let hover_sync_tracker = canvas(
            |bounds, window, _cx| window.insert_hitbox(bounds, HitboxBehavior::Normal),
            move |_bounds, hitbox, window, _cx| {
                let entity_move = entity_hover_sync.clone();

                window.on_mouse_event(move |_: &MouseMoveEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }

                    let hovered = hitbox.is_hovered(window);
                    let state = entity_move.read(cx);

                    if state.mouse_exited_window || state.workspaces_header_hovered != hovered {
                        entity_move.update(cx, |this, cx| {
                            this.mouse_exited_window = false;

                            this.set_workspaces_header_hovered(hovered, cx);
                        });
                    }
                });

                let entity_exit = entity_hover_sync;

                window.on_mouse_event(move |_: &MouseExitEvent, phase, _window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }

                    let state = entity_exit.read(cx);

                    if !state.mouse_exited_window || state.workspaces_header_hovered {
                        entity_exit.update(cx, |this, cx| {
                            this.mouse_exited_window = true;

                            this.set_workspaces_header_hovered(false, cx);
                        });
                    }
                });
            },
        )
        .absolute()
        .inset_0();

        div()
            .id("sidebar-workspaces-header")
            .debug_selector(|| "sidebar-workspaces-header".to_string())
            .group(section_group)
            .relative()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(4.0))
            .h(px(26.0))
            .mt(px(8.0))
            .mb(px(2.0))
            .pl(px(8.0))
            .pr(px(2.0))
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if *hovered && this.mouse_exited_window {
                    return;
                }

                this.set_workspaces_header_hovered(*hovered, cx);
            }))
            .child(hover_sync_tracker)
            .child(
                div()
                    .id("sidebar-workspaces-toggle")
                    .debug_selector(|| "sidebar-workspaces-toggle".to_string())
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .min_w_0()
                    .cursor_pointer()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(section_fg)
                    .hover(move |style| style.text_color(section_hover_fg))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _event, window, cx| {
                            window.prevent_default();

                            let now_open = this.disclosures.toggle(
                                workspaces_section_key(),
                                |this| &mut this.disclosures,
                                |_, _, _| {},
                                cx,
                            );

                            if !now_open && this.editing_target.is_some() {
                                this.cancel_rename(window, cx);
                            }

                            this.sync_relative_time_timer(cx);

                            cx.notify();
                        }),
                    )
                    .child(tr!(cx, "workspace.heading"))
                    .child(chevron_wrap),
            )
            .child(add_workspace_slot)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_workspace_group(
        &self,
        workspace: &WorkspaceConfig,
        ws_index: usize,
        tabs: &[WorkspaceTabRef],
        collapsed: bool,
        current_ms: u64,
        palette: &SidebarRowPalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let ws_group = SharedString::from(format!("ws-row-{}", workspace.id.as_str()));
        let ws_id_toggle = workspace.id.clone();
        let ws_id_new = workspace.id.clone();
        let ws_id_menu = workspace.id.clone();
        let ws_id_more = workspace.id.clone();
        let ws_name_menu = workspace.name.clone();
        let ws_name_more = workspace.name.clone();
        let ws_root_menu = workspace.root_path.clone();
        let ws_root_more = workspace.root_path.clone();
        let store_toggle = self.store.clone();
        let is_ws_more_open = self.open_workspace_menu_id() == Some(&workspace.id);
        let is_new_tab_open = self.open_new_tab_menu_id() == Some(&workspace.id);
        let is_ws_menu_open = is_ws_more_open || is_new_tab_open;

        let is_editing_ws = self.editing_target.as_ref()
            == Some(&SidebarInlineEdit::Workspace(workspace.id.clone()));

        let hover_surface = palette.hover_surface;
        let action_hover_bg = palette.action_hover_bg;
        let drop_bg = theme.accent_soft;
        let drop_border = theme.accent;
        let base_fg = theme.fg_muted;
        let hover_fg = theme.fg_secondary;
        let primary_fg = theme.fg_primary;

        let is_temporary = workspace.temporary;

        let folder_icon = match (is_temporary, collapsed) {
            (true, true) => IconName::FolderClock,
            (true, false) => IconName::FolderOpenClock,
            (false, true) => IconName::Folder,
            (false, false) => IconName::FolderOpen,
        };

        let ws_header = if is_editing_ws {
            div()
                .id(SharedString::from(format!(
                    "ws-header-edit-{}",
                    workspace.id.as_str()
                )))
                .debug_selector({
                    let ws_id = workspace.id.clone();

                    move || format!("ws-header-edit:{}", ws_id.as_str())
                })
                .flex()
                .items_center()
                .w_full()
                .h(px(32.0))
                .pl(px(7.0))
                .pr(px(8.0))
                .rounded(px(8.0))
                .bg(palette.selected_surface)
                .border_1()
                .border_color(palette.selected_border)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down_out(cx.listener(|this, _event, window, cx| {
                    this.cancel_rename(window, cx);
                }))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();

                        this.cancel_rename(window, cx);
                    }
                }))
                .child(
                    svg()
                        .path(folder_icon.path())
                        .size(px(16.0))
                        .flex_shrink_0()
                        .text_color(hover_fg),
                )
                .child(div().flex_1().min_w_0().child(self.rename_input.clone()))
                .into_any_element()
        } else {
            // Keep row highlight active while a workspace menu is open so the fade mask
            // underneath the action strip blends seamlessly into the row background.
            let header_bg = if is_ws_menu_open {
                hover_surface
            } else {
                Hsla::transparent_black()
            };

            let actions_fade = linear_gradient(
                90.0,
                linear_color_stop(hover_surface.opacity(0.0), 0.0),
                linear_color_stop(hover_surface, 0.34),
            );

            let more_btn_group =
                SharedString::from(format!("ws-more-btn-{}", workspace.id.as_str()));

            let add_btn_group = SharedString::from(format!("ws-add-btn-{}", workspace.id.as_str()));

            let this_ws_more = cx.entity().clone();
            let this_ws_new_tab = cx.entity().clone();

            let ws_more_btn = MenuTrigger::new(
                div()
                    .id(SharedString::from(format!(
                        "ws-more-{}",
                        workspace.id.as_str()
                    )))
                    .debug_selector({
                        let ws_id = workspace.id.clone();

                        move || format!("ws-more:{}", ws_id.as_str())
                    })
                    .group(more_btn_group.clone())
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(22.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .hover(move |style| style.bg(action_hover_bg))
                    .child(
                        svg()
                            .path(IconName::EllipsisVertical.path())
                            .size(px(13.0))
                            .flex_shrink_0()
                            .text_color(base_fg)
                            .group_hover(more_btn_group, move |style| style.text_color(primary_fg)),
                    ),
            )
            .open(is_ws_more_open)
            .on_open(move |bounds, _window, cx| {
                let ws_id = ws_id_more.clone();
                let ws_name = ws_name_more.clone();
                let ws_root = ws_root_more.clone();

                this_ws_more.update(cx, |this, cx| {
                    this.context_menu.open(
                        SidebarContextMenu::Workspace {
                            workspace_id: ws_id,
                            name: ws_name,
                            root_path: ws_root,
                            anchor: SidebarMenuAnchor::Button(bounds),
                        },
                        cx,
                    );
                });
            });

            let ws_add_btn = MenuTrigger::new(
                div()
                    .id(SharedString::from(format!(
                        "ws-add-chat-{}",
                        workspace.id.as_str()
                    )))
                    .debug_selector({
                        let ws_id = workspace.id.clone();

                        move || format!("ws-add-chat:{}", ws_id.as_str())
                    })
                    .group(add_btn_group.clone())
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(22.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .hover(move |style| style.bg(action_hover_bg))
                    .tooltip(tooltip_text(tr!(cx, "nav.new_chat")))
                    .child(
                        svg()
                            .path(IconName::Plus.path())
                            .size(px(14.0))
                            .flex_shrink_0()
                            .text_color(base_fg)
                            .group_hover(add_btn_group, move |style| style.text_color(primary_fg)),
                    ),
            )
            .open(is_new_tab_open)
            .on_open(move |bounds, _window, cx| {
                let ws_id = ws_id_new.clone();

                this_ws_new_tab.update(cx, |this, cx| {
                    this.context_menu.open(
                        SidebarContextMenu::NewTab {
                            workspace_id: ws_id,
                            anchor: SidebarMenuAnchor::Button(bounds),
                        },
                        cx,
                    );
                });
            });

            let drag_payload = DraggedWorkspace {
                workspace_id: workspace.id.clone(),
                name: workspace.name.clone(),
                index: ws_index,
            };

            let ws_id_can_drop = workspace.id.clone();
            let ws_id_drag_over = workspace.id.clone();
            let ws_id_on_drop = workspace.id.clone();

            let temp_badge_bg = theme.bg_control;
            let temp_badge_border = theme.border_subtle;
            let temp_badge_fg = theme.fg_muted;
            let temp_tooltip = tr!(cx, "workspace.temporary_tooltip");

            let mut ws_label_row = div()
                .debug_selector({
                    let ws_id = workspace.id.clone();

                    move || format!("ws-toggle:{}", ws_id.as_str())
                })
                .flex()
                .items_center()
                .gap(px(6.0))
                .flex_1()
                .min_w_0()
                .h_full()
                .pl(px(8.0))
                .pr(px(8.0))
                .child(
                    svg()
                        .path(folder_icon.path())
                        .size(px(16.0))
                        .flex_shrink_0()
                        .text_color(if is_ws_menu_open { hover_fg } else { base_fg })
                        .group_hover(ws_group.clone(), move |style| style.text_color(hover_fg)),
                )
                .child(
                    div()
                        .debug_selector({
                            let ws_id = workspace.id.clone();

                            move || format!("ws-name:{}", ws_id.as_str())
                        })
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(13.0))
                        .line_height(px(18.0))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(if is_ws_menu_open { hover_fg } else { base_fg })
                        .group_hover(ws_group.clone(), move |style| style.text_color(hover_fg))
                        .child(workspace.name.clone()),
                );

            if is_temporary {
                ws_label_row = ws_label_row.child(
                    div()
                        .debug_selector({
                            let ws_id = workspace.id.clone();

                            move || format!("ws-temp-badge:{}", ws_id.as_str())
                        })
                        .flex_shrink_0()
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded_full()
                        .bg(temp_badge_bg)
                        .border_1()
                        .border_color(temp_badge_border)
                        .text_size(px(10.0))
                        .line_height(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(temp_badge_fg)
                        .child(tr!(cx, "workspace.temporary_badge")),
                );
            }

            let mut header_row = div()
                .id(SharedString::from(format!(
                    "ws-header-{}",
                    workspace.id.as_str()
                )))
                .debug_selector({
                    let ws_id = workspace.id.clone();

                    move || format!("ws-header:{}", ws_id.as_str())
                })
                .group(ws_group.clone())
                .relative()
                .flex()
                .items_center()
                .w_full()
                .h(px(32.0))
                .rounded(px(8.0))
                .bg(header_bg)
                .cursor_pointer()
                .hover(move |style| style.bg(hover_surface))
                .on_mouse_down(MouseButton::Left, |_, window, _| {
                    window.prevent_default();
                })
                .on_click(move |_event, _window, cx| {
                    store_toggle.update(cx, |store, cx| {
                        store.toggle_workspace_collapsed(&ws_id_toggle, cx);
                    });
                })
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                        cx.stop_propagation();

                        this.context_menu.open(
                            SidebarContextMenu::Workspace {
                                workspace_id: ws_id_menu.clone(),
                                name: ws_name_menu.clone(),
                                root_path: ws_root_menu.clone(),
                                anchor: SidebarMenuAnchor::Cursor(
                                    event.position + point(px(2.0), px(2.0)),
                                ),
                            },
                            cx,
                        );
                    }),
                )
                .on_drag(drag_payload, |dragged, offset, _window, cx| {
                    cx.new(|_| DraggedWorkspacePreview {
                        name: dragged.name.clone(),
                        cursor_offset: offset,
                    })
                })
                .can_drop(move |value, _window, _cx| {
                    value
                        .downcast_ref::<DraggedWorkspace>()
                        .is_some_and(|item| item.workspace_id != ws_id_can_drop)
                })
                .drag_over::<DraggedWorkspace>(move |style, dragged, _window, _cx| {
                    if dragged.workspace_id == ws_id_drag_over {
                        return style;
                    }

                    let highlighted = style.bg(drop_bg);

                    if dragged.index < ws_index {
                        highlighted.border_b_2().border_color(drop_border)
                    } else {
                        highlighted.border_t_2().border_color(drop_border)
                    }
                })
                .on_drop(
                    cx.listener(move |this, dragged: &DraggedWorkspace, _window, cx| {
                        if dragged.workspace_id != ws_id_on_drop {
                            let result = this.store.update(cx, |store, cx| {
                                store.reorder_workspace(&dragged.workspace_id, &ws_id_on_drop, cx)
                            });

                            if let Err(err) = result {
                                this.overlays.update(cx, |overlays, cx| {
                                    overlays.push_toast(
                                        ToastTone::Error,
                                        "Reorder failed",
                                        Some(err.to_string().into()),
                                        cx,
                                    );
                                });
                            }
                        }
                    }),
                )
                .child(ws_label_row)
                .child(
                    // Stop left mouse-down and click propagation on the hover action strip
                    // instead of occluding hitboxes so the parent row keeps `group_hover` active.
                    div()
                        .id(SharedString::from(format!(
                            "ws-actions-{}",
                            workspace.id.as_str()
                        )))
                        .debug_selector({
                            let ws_id = workspace.id.clone();

                            move || format!("ws-actions:{}", ws_id.as_str())
                        })
                        .absolute()
                        .right(px(4.0))
                        .top_0()
                        .bottom_0()
                        .flex()
                        .items_center()
                        .gap(px(2.0))
                        .pl(px(16.0))
                        .rounded_r(px(8.0))
                        .bg(actions_fade)
                        .opacity(if is_ws_menu_open { 1.0 } else { 0.0 })
                        .group_hover(ws_group, |style| style.opacity(1.0))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(ws_more_btn)
                        .child(ws_add_btn),
                );

            if is_temporary {
                header_row = header_row.tooltip(tooltip_text(temp_tooltip));
            }

            header_row.into_any_element()
        };

        let ws_key = workspace_disclosure_key(&workspace.id);
        let is_open = self.disclosures.is_open(&ws_key);
        let is_mounted = self.disclosures.is_mounted(&ws_key);
        let initial_open = self.disclosures.initial_open(&ws_key);

        let mut group = div().flex().flex_col().child(ws_header);

        if !is_mounted {
            return group;
        }

        // Put the 1px spacing inside the collapsible body so collapsing to 0px and unmounting
        // produces zero vertical jump for sibling workspaces below.
        let mut body = div()
            .relative()
            .flex()
            .flex_col()
            .gap(px(1.0))
            .pt(px(1.0))
            .pl(px(WORKSPACE_TAB_BODY_INDENT))
            .w_full();

        if tabs.is_empty() {
            body = body.child(
                div()
                    .debug_selector({
                        let ws_id = workspace.id.clone();

                        move || format!("ws-empty:{}", ws_id.as_str())
                    })
                    .pl(px(10.0))
                    .pr(px(8.0))
                    .py(px(6.0))
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted.opacity(0.60))
                    .child(tr!(cx, "chat.none")),
            );
        } else {
            for (tab_index, tab) in tabs.iter().enumerate() {
                match tab {
                    WorkspaceTabRef::Chat(chat_id) => {
                        if let Some(chat) = self
                            .last_slice
                            .chats
                            .iter()
                            .find(|chat| &chat.chat_id == chat_id)
                        {
                            body = body.child(
                                self.render_chat_row(chat, tab_index, current_ms, palette, cx),
                            );
                        }
                    }
                    WorkspaceTabRef::Terminal(term_id) => {
                        if let Some(term) = self
                            .last_slice
                            .terminals
                            .iter()
                            .find(|term| &term.id == term_id)
                        {
                            body = body.child(
                                self.render_terminal_row(term, tab_index, current_ms, palette, cx),
                            );
                        }
                    }
                }
            }
        }

        if !is_open {
            body = body.child(div().absolute().inset_0().occlude());
        }

        let reveal_selector_ws_id = workspace.id.clone();

        group = group.child(
            div()
                .w_full()
                .debug_selector(move || {
                    format!("ws-body-reveal:{}", reveal_selector_ws_id.as_str())
                })
                .child(
                    CollapsibleReveal::new(
                        SharedString::from(format!("ws-body-reveal-{}", workspace.id.as_str())),
                        is_open,
                        body,
                    )
                    .initial_open(initial_open),
                ),
        );

        group
    }

    fn render_chat_row(
        &self,
        chat: &ChatSummary,
        chat_index: usize,
        current_ms: u64,
        palette: &SidebarRowPalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();

        let is_selected = self.last_slice.active_surface == ActiveSurface::Workspace
            && self.last_slice.active_chat_id.as_ref() == Some(&chat.chat_id);

        let is_editing =
            self.editing_target.as_ref() == Some(&SidebarInlineEdit::Chat(chat.chat_id.clone()));

        if is_editing {
            return div()
                .id(SharedString::from(format!(
                    "chat-row-edit-{}",
                    chat.chat_id.as_str()
                )))
                .debug_selector({
                    let chat_id = chat.chat_id.clone();

                    move || format!("chat-row-edit:{}", chat_id.as_str())
                })
                .flex()
                .items_center()
                .w_full()
                .h(px(32.0))
                .pl(px(3.0))
                .pr(px(8.0))
                .rounded(px(8.0))
                .bg(palette.selected_surface)
                .border_1()
                .border_color(palette.selected_border)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down_out(cx.listener(|this, _event, window, cx| {
                    this.cancel_rename(window, cx);
                }))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();

                        this.cancel_rename(window, cx);
                    }
                }))
                .child(self.rename_input.clone());
        }

        let is_chat_menu_open = self.open_chat_menu_id() == Some(&chat.chat_id);
        let row_group = SharedString::from(format!("chat-row-{}", chat.chat_id.as_str()));
        let hover_surface = palette.hover_surface;
        let selected_surface = palette.selected_surface;
        let action_hover_bg = palette.action_hover_bg;
        let drop_bg = theme.accent_soft;
        let drop_border = theme.accent;

        let (row_bg, row_border, action_surface) = if is_selected {
            (selected_surface, palette.selected_border, selected_surface)
        } else if is_chat_menu_open {
            (hover_surface, Hsla::transparent_black(), hover_surface)
        } else {
            (
                Hsla::transparent_black(),
                Hsla::transparent_black(),
                hover_surface,
            )
        };

        let title_fg = if is_selected || is_chat_menu_open {
            theme.fg_primary
        } else if chat.hibernated {
            theme.fg_muted
        } else {
            theme.fg_secondary
        };

        let provider_meta = self.provider_meta(&chat.provider_id);

        let provider_logo = ProviderLogo::resolve(
            Some(chat.provider_kind),
            provider_meta.map(|meta| meta.icon.as_str()),
        );

        let provider_accent = provider_meta.and_then(|meta| meta.accent_color.clone());

        let hover_title_fg = theme.fg_primary;
        let base_action_fg = theme.fg_muted;
        let hover_action_fg = theme.fg_primary;
        let chat_id_select = chat.chat_id.clone();
        let chat_id_rename = chat.chat_id.clone();
        let chat_id_menu = chat.chat_id.clone();
        let chat_id_archive = chat.chat_id.clone();
        let display_title = display_chat_title(&chat.title, cx);
        let title_for_rename = display_title.to_string();
        let title_for_menu = display_title.to_string();
        let title_for_archive = display_title.to_string();
        let title_for_drag = display_title.to_string();
        let hibernated_for_menu = chat.hibernated;
        let store_select = self.store.clone();
        let relative = format_relative_time(chat.updated_at_ms, current_ms);

        let actions_fade = linear_gradient(
            90.0,
            linear_color_stop(action_surface.opacity(0.0), 0.0),
            linear_color_stop(action_surface, 0.34),
        );

        let archive_btn_group =
            SharedString::from(format!("chat-archive-btn-{}", chat.chat_id.as_str()));

        let tab_ref = WorkspaceTabRef::Chat(chat.chat_id.clone());

        let drag_payload = DraggedWorkspaceTab {
            tab: tab_ref.clone(),
            workspace_id: chat.workspace_id.clone(),
            title: title_for_drag,
            icon: DraggedTabIcon::Chat {
                provider_logo,
                provider_accent,
            },
            index: chat_index,
        };

        let ws_id_can_drop = chat.workspace_id.clone();
        let tab_can_drop = tab_ref.clone();
        let ws_id_drag_over = chat.workspace_id.clone();
        let tab_drag_over = tab_ref.clone();
        let ws_id_on_drop = chat.workspace_id.clone();
        let tab_on_drop = tab_ref;

        let mut title_cluster = div().flex().items_center().gap(px(4.0)).flex_1().min_w_0();

        if chat.parent_chat_id.is_some() {
            title_cluster = title_cluster.child(
                div()
                    .id(SharedString::from(format!(
                        "chat-row-fork-{}",
                        chat.chat_id.as_str()
                    )))
                    .debug_selector({
                        let chat_id = chat.chat_id.clone();

                        move || format!("chat-row-fork:{}", chat_id.as_str())
                    })
                    .flex_shrink_0()
                    .tooltip(tooltip_text(tr!(cx, "chat.fork_tooltip")))
                    .child(
                        Icon::new(IconName::GitFork)
                            .size(px(11.5))
                            .color(theme.fg_muted),
                    ),
            );
        }

        title_cluster = title_cluster.child(
            div()
                .debug_selector({
                    let chat_id = chat.chat_id.clone();

                    move || format!("chat-row-title:{}", chat_id.as_str())
                })
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(13.0))
                .line_height(px(18.0))
                .font_weight(FontWeight::NORMAL)
                .text_color(title_fg)
                .group_hover(row_group.clone(), move |style| {
                    style.text_color(hover_title_fg)
                })
                .child(display_title),
        );

        if chat.has_external_update {
            title_cluster = title_cluster.child(
                div()
                    .id(SharedString::from(format!(
                        "chat-row-ext-dot-{}",
                        chat.chat_id.as_str()
                    )))
                    .debug_selector({
                        let chat_id = chat.chat_id.clone();

                        move || format!("chat-row-external-dot:{}", chat_id.as_str())
                    })
                    .size(px(6.0))
                    .rounded_full()
                    .flex_shrink_0()
                    .bg(theme.danger)
                    .tooltip(tooltip_text(tr!(cx, "chat.external_update_tooltip"))),
            );
        }

        // 20px body indent + 1px border + 9px left padding = 30px, keeping conversation
        // titles vertically aligned with workspace names (8px + 16px folder + 6px gap)
        // while trimming the row pill's left edge to hug the text.
        let mut row = div()
            .id(SharedString::from(format!(
                "chat-row-{}",
                chat.chat_id.as_str()
            )))
            .debug_selector({
                let chat_id = chat.chat_id.clone();

                move || format!("chat-row:{}", chat_id.as_str())
            })
            .group(row_group.clone())
            .relative()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .h(px(32.0))
            .pl(px(9.0))
            .pr(px(8.0))
            .rounded(px(8.0))
            .bg(row_bg)
            .border_1()
            .border_color(row_border)
            .cursor_pointer();

        if !is_selected {
            row = row.hover(move |style| style.bg(hover_surface));
        }

        row.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                if event.click_count >= 2 {
                    cx.stop_propagation();

                    this.start_rename(chat_id_rename.clone(), &title_for_rename, window, cx);

                    return;
                }

                store_select.update(cx, |store, cx| {
                    store.select_chat(&chat_id_select, cx);
                });
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                cx.stop_propagation();

                this.context_menu.open(
                    SidebarContextMenu::Chat {
                        chat_id: chat_id_menu.clone(),
                        display_title: title_for_menu.clone(),
                        hibernated: hibernated_for_menu,
                        anchor: SidebarMenuAnchor::Cursor(event.position + point(px(2.0), px(2.0))),
                    },
                    cx,
                );
            }),
        )
        .on_drag(drag_payload, |dragged, offset, _window, cx| {
            cx.new(|_| DraggedTabPreview {
                title: dragged.title.clone(),
                icon: dragged.icon.clone(),
                cursor_offset: offset,
            })
        })
        .can_drop(move |value, _window, _cx| {
            value
                .downcast_ref::<DraggedWorkspaceTab>()
                .is_some_and(|item| item.workspace_id == ws_id_can_drop && item.tab != tab_can_drop)
        })
        .drag_over::<DraggedWorkspaceTab>(move |style, dragged, _window, _cx| {
            if dragged.workspace_id != ws_id_drag_over || dragged.tab == tab_drag_over {
                return style;
            }

            let highlighted = style.bg(drop_bg);

            if dragged.index < chat_index {
                highlighted.border_b_2().border_color(drop_border)
            } else {
                highlighted.border_t_2().border_color(drop_border)
            }
        })
        .on_drop(
            cx.listener(move |this, dragged: &DraggedWorkspaceTab, _window, cx| {
                if dragged.workspace_id == ws_id_on_drop && dragged.tab != tab_on_drop {
                    this.store.update(cx, |store, cx| {
                        store.reorder_workspace_tab(
                            &dragged.workspace_id,
                            &dragged.tab,
                            &tab_on_drop,
                            cx,
                        );
                    });
                }
            }),
        )
        .child(title_cluster)
        .child(
            div()
                .debug_selector({
                    let chat_id = chat.chat_id.clone();

                    move || format!("chat-row-status:{}", chat_id.as_str())
                })
                .flex()
                .items_center()
                .justify_end()
                .pl(px(2.0))
                .flex_shrink_0()
                .opacity(1.0)
                .group_hover(row_group.clone(), |style| style.opacity(0.0))
                .child(render_chat_trailing_status(chat, relative, cx)),
        )
        .child(
            div()
                .debug_selector({
                    let chat_id = chat.chat_id.clone();

                    move || format!("chat-row-actions:{}", chat_id.as_str())
                })
                .absolute()
                .right(px(4.0))
                .top_0()
                .bottom_0()
                .flex()
                .items_center()
                .pl(px(18.0))
                .rounded_r(px(7.0))
                .bg(actions_fade)
                .opacity(0.0)
                .group_hover(row_group, |style| style.opacity(1.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "chat-row-archive-{}",
                            chat.chat_id.as_str()
                        )))
                        .debug_selector({
                            let chat_id = chat.chat_id.clone();

                            move || format!("chat-row-archive:{}", chat_id.as_str())
                        })
                        .group(archive_btn_group.clone())
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(22.0))
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .hover(move |style| style.bg(action_hover_bg))
                        .tooltip(tooltip_text(tr!(cx, "chat.archive")))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _event, _window, cx| {
                                cx.stop_propagation();

                                this.request_archive_chat(
                                    chat_id_archive.clone(),
                                    title_for_archive.clone(),
                                    cx,
                                );
                            }),
                        )
                        .child(
                            svg()
                                .path(IconName::Archive.path())
                                .size(px(13.0))
                                .flex_shrink_0()
                                .text_color(base_action_fg)
                                .group_hover(archive_btn_group, move |style| {
                                    style.text_color(hover_action_fg)
                                }),
                        ),
                ),
        )
    }

    fn render_terminal_row(
        &self,
        term: &TerminalSummary,
        tab_index: usize,
        current_ms: u64,
        palette: &SidebarRowPalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();

        let is_selected = self.last_slice.active_surface == ActiveSurface::Workspace
            && self.last_slice.active_terminal_id.as_ref() == Some(&term.id);

        let is_editing =
            self.editing_target.as_ref() == Some(&SidebarInlineEdit::Terminal(term.id.clone()));

        if is_editing {
            return div()
                .id(SharedString::from(format!(
                    "terminal-row-edit-{}",
                    term.id.as_str()
                )))
                .debug_selector({
                    let term_id = term.id.clone();

                    move || format!("terminal-row-edit:{}", term_id.as_str())
                })
                .flex()
                .items_center()
                .w_full()
                .h(px(32.0))
                .pl(px(3.0))
                .pr(px(8.0))
                .rounded(px(8.0))
                .bg(palette.selected_surface)
                .border_1()
                .border_color(palette.selected_border)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down_out(cx.listener(|this, _event, window, cx| {
                    this.cancel_rename(window, cx);
                }))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();

                        this.cancel_rename(window, cx);
                    }
                }))
                .child(self.rename_input.clone());
        }

        let is_menu_open = self.open_terminal_menu_id() == Some(&term.id);
        let row_group = SharedString::from(format!("terminal-row-{}", term.id.as_str()));
        let hover_surface = palette.hover_surface;
        let selected_surface = palette.selected_surface;
        let action_hover_bg = palette.action_hover_bg;
        let drop_bg = theme.accent_soft;
        let drop_border = theme.accent;

        let (row_bg, row_border, action_surface) = if is_selected {
            (selected_surface, palette.selected_border, selected_surface)
        } else if is_menu_open {
            (hover_surface, Hsla::transparent_black(), hover_surface)
        } else {
            (
                Hsla::transparent_black(),
                Hsla::transparent_black(),
                hover_surface,
            )
        };

        let title_fg = if is_selected || is_menu_open {
            theme.fg_primary
        } else if term.hibernated {
            theme.fg_muted
        } else {
            theme.fg_secondary
        };

        let profile_icon_key = find_terminal_profile(
            &self.last_slice.terminal_profiles,
            term.profile_id.as_ref().map(|id| id.as_str()),
        )
        .map(|profile| profile.icon);

        let icon_name = terminal_profile_icon(profile_icon_key);
        let fallback_title = tr!(cx, "terminal.default_title");
        let display_title = term.display_title(&self.last_slice.terminal_profiles, &fallback_title);

        let hover_title_fg = theme.fg_primary;
        let base_action_fg = theme.fg_muted;
        let hover_action_fg = theme.fg_primary;
        let term_id_select = term.id.clone();
        let term_id_rename = term.id.clone();
        let term_id_menu = term.id.clone();
        let term_id_close = term.id.clone();

        let title_for_rename = term
            .custom_title
            .clone()
            .unwrap_or_else(|| display_title.clone());

        let title_for_menu = display_title.clone();
        let title_for_close = display_title.clone();
        let title_for_drag = display_title.clone();
        let hibernated_for_menu = term.hibernated;
        let store_select = self.store.clone();
        let relative = format_relative_time(term.updated_at_ms, current_ms);

        let actions_fade = linear_gradient(
            90.0,
            linear_color_stop(action_surface.opacity(0.0), 0.0),
            linear_color_stop(action_surface, 0.34),
        );

        let close_btn_group =
            SharedString::from(format!("terminal-close-btn-{}", term.id.as_str()));

        let tab_ref = WorkspaceTabRef::Terminal(term.id.clone());

        let drag_payload = DraggedWorkspaceTab {
            tab: tab_ref.clone(),
            workspace_id: term.workspace_id.clone(),
            title: title_for_drag,
            icon: DraggedTabIcon::Terminal(icon_name),
            index: tab_index,
        };

        let ws_id_can_drop = term.workspace_id.clone();
        let tab_can_drop = tab_ref.clone();
        let ws_id_drag_over = term.workspace_id.clone();
        let tab_drag_over = tab_ref.clone();
        let ws_id_on_drop = term.workspace_id.clone();
        let tab_on_drop = tab_ref;

        let title_cluster = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .flex_1()
            .min_w_0()
            .child(
                Icon::new(icon_name)
                    .size(px(13.0))
                    .color(if term.hibernated {
                        theme.fg_muted.opacity(0.70)
                    } else {
                        theme.fg_muted
                    }),
            )
            .child(
                div()
                    .debug_selector({
                        let term_id = term.id.clone();

                        move || format!("terminal-row-title:{}", term_id.as_str())
                    })
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(13.0))
                    .line_height(px(18.0))
                    .font_weight(FontWeight::NORMAL)
                    .text_color(title_fg)
                    .group_hover(row_group.clone(), move |style| {
                        style.text_color(hover_title_fg)
                    })
                    .child(display_title),
            );

        let mut row = div()
            .id(SharedString::from(format!(
                "terminal-row-{}",
                term.id.as_str()
            )))
            .debug_selector({
                let term_id = term.id.clone();

                move || format!("terminal-row:{}", term_id.as_str())
            })
            .group(row_group.clone())
            .relative()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .h(px(32.0))
            .pl(px(9.0))
            .pr(px(8.0))
            .rounded(px(8.0))
            .bg(row_bg)
            .border_1()
            .border_color(row_border)
            .cursor_pointer();

        if !is_selected {
            row = row.hover(move |style| style.bg(hover_surface));
        }

        row.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                if event.click_count >= 2 {
                    cx.stop_propagation();

                    this.start_terminal_rename(
                        term_id_rename.clone(),
                        &title_for_rename,
                        window,
                        cx,
                    );

                    return;
                }

                store_select.update(cx, |store, cx| {
                    store.select_terminal(&term_id_select, cx);
                });
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                cx.stop_propagation();

                this.context_menu.open(
                    SidebarContextMenu::Terminal {
                        terminal_id: term_id_menu.clone(),
                        display_title: title_for_menu.clone(),
                        hibernated: hibernated_for_menu,
                        anchor: SidebarMenuAnchor::Cursor(event.position + point(px(2.0), px(2.0))),
                    },
                    cx,
                );
            }),
        )
        .on_drag(drag_payload, |dragged, offset, _window, cx| {
            cx.new(|_| DraggedTabPreview {
                title: dragged.title.clone(),
                icon: dragged.icon.clone(),
                cursor_offset: offset,
            })
        })
        .can_drop(move |value, _window, _cx| {
            value
                .downcast_ref::<DraggedWorkspaceTab>()
                .is_some_and(|item| item.workspace_id == ws_id_can_drop && item.tab != tab_can_drop)
        })
        .drag_over::<DraggedWorkspaceTab>(move |style, dragged, _window, _cx| {
            if dragged.workspace_id != ws_id_drag_over || dragged.tab == tab_drag_over {
                return style;
            }

            let highlighted = style.bg(drop_bg);

            if dragged.index < tab_index {
                highlighted.border_b_2().border_color(drop_border)
            } else {
                highlighted.border_t_2().border_color(drop_border)
            }
        })
        .on_drop(
            cx.listener(move |this, dragged: &DraggedWorkspaceTab, _window, cx| {
                if dragged.workspace_id == ws_id_on_drop && dragged.tab != tab_on_drop {
                    this.store.update(cx, |store, cx| {
                        store.reorder_workspace_tab(
                            &dragged.workspace_id,
                            &dragged.tab,
                            &tab_on_drop,
                            cx,
                        );
                    });
                }
            }),
        )
        .child(title_cluster)
        .child(
            div()
                .debug_selector({
                    let term_id = term.id.clone();

                    move || format!("terminal-row-status:{}", term_id.as_str())
                })
                .flex()
                .items_center()
                .justify_end()
                .pl(px(2.0))
                .flex_shrink_0()
                .opacity(1.0)
                .group_hover(row_group.clone(), |style| style.opacity(0.0))
                .child(render_terminal_trailing_status(term, relative, cx)),
        )
        .child(
            div()
                .debug_selector({
                    let term_id = term.id.clone();

                    move || format!("terminal-row-actions:{}", term_id.as_str())
                })
                .absolute()
                .right(px(4.0))
                .top_0()
                .bottom_0()
                .flex()
                .items_center()
                .pl(px(18.0))
                .rounded_r(px(7.0))
                .bg(actions_fade)
                .opacity(0.0)
                .group_hover(row_group, |style| style.opacity(1.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "terminal-row-close-{}",
                            term.id.as_str()
                        )))
                        .debug_selector({
                            let term_id = term.id.clone();

                            move || format!("terminal-row-close:{}", term_id.as_str())
                        })
                        .group(close_btn_group.clone())
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(22.0))
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .hover(move |style| style.bg(action_hover_bg))
                        .tooltip(tooltip_text(tr!(cx, "terminal.close_tab")))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _event, _window, cx| {
                                cx.stop_propagation();

                                this.request_close_terminal(
                                    term_id_close.clone(),
                                    title_for_close.clone(),
                                    cx,
                                );
                            }),
                        )
                        .child(
                            svg()
                                .path(IconName::X.path())
                                .size(px(13.0))
                                .flex_shrink_0()
                                .text_color(base_action_fg)
                                .group_hover(close_btn_group, move |style| {
                                    style.text_color(hover_action_fg)
                                }),
                        ),
                ),
        )
    }

    fn render_context_menu(&self, cx: &Context<Self>) -> Option<ContextMenu> {
        let (menu, is_open) = self.context_menu.current()?;
        let this_dismiss = cx.entity().clone();

        let (id, anchor, items) = match menu {
            SidebarContextMenu::Chat {
                chat_id,
                display_title,
                hibernated,
                anchor,
            } => {
                let this_rename = cx.entity().clone();
                let this_fork = cx.entity().clone();
                let this_hib = cx.entity().clone();
                let this_archive = cx.entity().clone();
                let this_close = cx.entity().clone();
                let this_del = cx.entity().clone();

                let chat_id_rename = chat_id.clone();
                let title_rename = display_title.clone();
                let chat_id_fork = chat_id.clone();
                let chat_id_hib = chat_id.clone();
                let title_hib = display_title.clone();
                let chat_id_archive = chat_id.clone();
                let title_archive = display_title.clone();
                let chat_id_close = chat_id.clone();
                let title_close = display_title.clone();
                let chat_id_del = chat_id.clone();
                let title_del = display_title.clone();
                let is_hibernated = *hibernated;

                let hib_label = if is_hibernated {
                    tr!(cx, "chat.resume")
                } else {
                    tr!(cx, "chat.hibernate")
                };

                let hib_icon = if is_hibernated {
                    IconName::Play
                } else {
                    IconName::Moon
                };

                let items = vec![
                    ContextMenuItem::action(tr!(cx, "chat.rename"), move |window, cx| {
                        this_rename.update(cx, |this, cx| {
                            this.start_rename(chat_id_rename.clone(), &title_rename, window, cx);
                        });
                    })
                    .with_icon(IconName::Pencil)
                    .with_debug_selector("sidebar-chat-menu-rename"),
                    ContextMenuItem::action(tr!(cx, "chat.fork"), move |_window, cx| {
                        this_fork.update(cx, |this, cx| {
                            let result = this
                                .store
                                .update(cx, |store, cx| store.fork_chat(&chat_id_fork, cx));

                            if let Err(err) = result {
                                this.overlays.update(cx, |overlays, cx| {
                                    overlays.push_toast(
                                        ToastTone::Error,
                                        "Fork failed",
                                        Some(err.to_string().into()),
                                        cx,
                                    );
                                });
                            }
                        });
                    })
                    .with_icon(IconName::GitFork)
                    .with_debug_selector("sidebar-chat-menu-fork"),
                    ContextMenuItem::action(hib_label, move |_window, cx| {
                        this_hib.update(cx, |this, cx| {
                            this.request_hibernate_or_resume_chat(
                                chat_id_hib.clone(),
                                title_hib.clone(),
                                is_hibernated,
                                cx,
                            );
                        });
                    })
                    .with_icon(hib_icon)
                    .with_debug_selector("sidebar-chat-menu-hibernate"),
                    ContextMenuItem::action(tr!(cx, "chat.archive"), move |_window, cx| {
                        this_archive.update(cx, |this, cx| {
                            this.request_archive_chat(
                                chat_id_archive.clone(),
                                title_archive.clone(),
                                cx,
                            );
                        });
                    })
                    .with_icon(IconName::Archive)
                    .with_debug_selector("sidebar-chat-menu-archive"),
                    ContextMenuItem::action(tr!(cx, "chat.close_tab"), move |_window, cx| {
                        this_close.update(cx, |this, cx| {
                            this.request_close_chat(chat_id_close.clone(), title_close.clone(), cx);
                        });
                    })
                    .with_icon(IconName::X)
                    .with_debug_selector("sidebar-chat-menu-close"),
                    ContextMenuItem::Separator,
                    ContextMenuItem::action(tr!(cx, "chat.delete"), move |_window, cx| {
                        this_del.update(cx, |this, cx| {
                            this.overlays.update(cx, |overlays, cx| {
                                overlays.confirm_delete_chat(
                                    chat_id_del.clone(),
                                    title_del.clone(),
                                    cx,
                                );
                            });
                        });
                    })
                    .with_icon(IconName::Trash)
                    .with_debug_selector("sidebar-chat-menu-delete")
                    .danger(),
                ];

                ("sidebar-chat-context-menu", *anchor, items)
            }
            SidebarContextMenu::Terminal {
                terminal_id,
                display_title,
                hibernated,
                anchor,
            } => {
                let this_rename = cx.entity().clone();
                let this_restart = cx.entity().clone();
                let this_hib = cx.entity().clone();
                let this_close = cx.entity().clone();

                let term_id_rename = terminal_id.clone();

                let title_rename = self
                    .last_slice
                    .terminals
                    .iter()
                    .find(|t| &t.id == terminal_id)
                    .and_then(|t| t.custom_title.clone())
                    .unwrap_or_else(|| display_title.clone());

                let term_id_restart = terminal_id.clone();
                let term_id_hib = terminal_id.clone();
                let title_hib = display_title.clone();
                let term_id_close = terminal_id.clone();
                let title_close = display_title.clone();
                let is_hibernated = *hibernated;

                let hib_label = if is_hibernated {
                    tr!(cx, "terminal.resume")
                } else {
                    tr!(cx, "terminal.hibernate")
                };

                let hib_icon = if is_hibernated {
                    IconName::Play
                } else {
                    IconName::Moon
                };

                let mut items = vec![
                    ContextMenuItem::action(tr!(cx, "terminal.rename"), move |window, cx| {
                        this_rename.update(cx, |this, cx| {
                            this.start_terminal_rename(
                                term_id_rename.clone(),
                                &title_rename,
                                window,
                                cx,
                            );
                        });
                    })
                    .with_icon(IconName::Pencil)
                    .with_debug_selector("sidebar-terminal-menu-rename"),
                ];

                if !is_hibernated {
                    items.push(
                        ContextMenuItem::action(tr!(cx, "terminal.restart"), move |_window, cx| {
                            this_restart.update(cx, |this, cx| {
                                this.overlays.update(cx, |overlays, cx| {
                                    overlays.request_terminal_restart(term_id_restart.clone(), cx);
                                });
                            });
                        })
                        .with_icon(IconName::RotateCcw)
                        .with_debug_selector("sidebar-terminal-menu-restart"),
                    );
                }

                items.push(
                    ContextMenuItem::action(hib_label, move |_window, cx| {
                        this_hib.update(cx, |this, cx| {
                            this.request_hibernate_or_resume_terminal(
                                term_id_hib.clone(),
                                title_hib.clone(),
                                is_hibernated,
                                cx,
                            );
                        });
                    })
                    .with_icon(hib_icon)
                    .with_debug_selector("sidebar-terminal-menu-hibernate"),
                );

                items.push(ContextMenuItem::Separator);

                items.push(
                    ContextMenuItem::action(tr!(cx, "terminal.close_tab"), move |_window, cx| {
                        this_close.update(cx, |this, cx| {
                            this.request_close_terminal(
                                term_id_close.clone(),
                                title_close.clone(),
                                cx,
                            );
                        });
                    })
                    .with_icon(IconName::X)
                    .with_debug_selector("sidebar-terminal-menu-close")
                    .danger(),
                );

                ("sidebar-terminal-context-menu", *anchor, items)
            }
            SidebarContextMenu::Workspace {
                workspace_id,
                name,
                root_path,
                anchor,
            } => {
                let open_chat_count = self
                    .last_slice
                    .chats
                    .iter()
                    .filter(|chat| &chat.workspace_id == workspace_id)
                    .count();

                let open_term_count = self
                    .last_slice
                    .terminals
                    .iter()
                    .filter(|term| &term.workspace_id == workspace_id && term.is_workspace_tab())
                    .count();

                let open_count = open_chat_count + open_term_count;

                let non_hibernated_chat_count = self
                    .last_slice
                    .chats
                    .iter()
                    .filter(|chat| &chat.workspace_id == workspace_id && !chat.hibernated)
                    .count();

                let non_hibernated_term_count = self
                    .last_slice
                    .terminals
                    .iter()
                    .filter(|term| {
                        &term.workspace_id == workspace_id
                            && term.is_workspace_tab()
                            && !term.hibernated
                    })
                    .count();

                let non_hibernated_count = non_hibernated_chat_count + non_hibernated_term_count;

                let is_temporary = self
                    .last_slice
                    .workspaces
                    .iter()
                    .find(|ws| &ws.id == workspace_id)
                    .is_some_and(|ws| ws.temporary);

                let this_activate = cx.entity().clone();
                let this_new = cx.entity().clone();
                let this_new_term = cx.entity().clone();
                let this_history = cx.entity().clone();
                let this_copy = cx.entity().clone();
                let this_rename = cx.entity().clone();
                let this_settings = cx.entity().clone();
                let this_hib_all = cx.entity().clone();
                let this_close_all = cx.entity().clone();
                let this_del = cx.entity().clone();

                let ws_id_activate = workspace_id.clone();
                let ws_id_new = workspace_id.clone();
                let ws_id_new_term = workspace_id.clone();
                let ws_id_history = workspace_id.clone();
                let ws_root_open = root_path.clone();
                let ws_root_copy = root_path.clone();
                let ws_id_rename = workspace_id.clone();
                let ws_name_rename = name.clone();
                let ws_id_settings = workspace_id.clone();
                let ws_id_hib = workspace_id.clone();
                let ws_name_hib = name.clone();
                let ws_id_close = workspace_id.clone();
                let ws_name_close = name.clone();
                let ws_id_del = workspace_id.clone();
                let ws_name_del = name.clone();

                let mut items = Vec::new();

                if is_temporary {
                    items.push(
                        ContextMenuItem::action(
                            tr!(cx, "workspace.activate"),
                            move |_window, cx| {
                                this_activate.update(cx, |this, cx| {
                                    let result = this.store.update(cx, |store, cx| {
                                        store.activate_workspace(&ws_id_activate, cx)
                                    });

                                    match result {
                                        Ok(true) => {
                                            this.overlays.update(cx, |overlays, cx| {
                                                overlays.push_toast(
                                                    ToastTone::Success,
                                                    tr!(cx, "workspace.activated"),
                                                    None,
                                                    cx,
                                                );
                                            });
                                        }
                                        Ok(false) => {}
                                        Err(err) => {
                                            this.overlays.update(cx, |overlays, cx| {
                                                overlays.push_toast(
                                                    ToastTone::Error,
                                                    tr!(cx, "workspace.activate"),
                                                    Some(err.to_string().into()),
                                                    cx,
                                                );
                                            });
                                        }
                                    }
                                });
                            },
                        )
                        .with_icon(IconName::Check)
                        .with_debug_selector("sidebar-ws-menu-activate"),
                    );

                    items.push(ContextMenuItem::Separator);
                }

                items.extend([
                    ContextMenuItem::action(tr!(cx, "nav.new_chat"), move |_window, cx| {
                        this_new.update(cx, |this, cx| {
                            this.create_chat_or_prompt_workspace(Some(ws_id_new.clone()), None, cx);
                        });
                    })
                    .with_icon(IconName::Plus)
                    .with_debug_selector("sidebar-ws-menu-new-chat"),
                    ContextMenuItem::action(tr!(cx, "terminal.new"), move |_window, cx| {
                        this_new_term.update(cx, |this, cx| {
                            this.create_terminal_or_prompt_workspace(
                                Some(ws_id_new_term.clone()),
                                None,
                                cx,
                            );
                        });
                    })
                    .with_icon(IconName::Terminal)
                    .with_debug_selector("sidebar-ws-menu-new-terminal"),
                    ContextMenuItem::action(tr!(cx, "workspace.history"), move |_window, cx| {
                        this_history.update(cx, |this, cx| {
                            this.overlays.update(cx, |overlays, cx| {
                                overlays.open_project_history(ws_id_history.clone(), cx);
                            });
                        });
                    })
                    .with_icon(IconName::History)
                    .with_debug_selector("sidebar-ws-menu-history"),
                    ContextMenuItem::Separator,
                    ContextMenuItem::action(
                        tr!(cx, "workspace.open_in_file_manager"),
                        move |_window, cx| {
                            cx.open_with_system(Path::new(&ws_root_open));
                        },
                    )
                    .with_icon(IconName::FolderOpen)
                    .with_debug_selector("sidebar-ws-menu-reveal"),
                    ContextMenuItem::action(tr!(cx, "workspace.copy_path"), move |_window, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(ws_root_copy.clone()));

                        this_copy.update(cx, |this, cx| {
                            this.overlays.update(cx, |overlays, cx| {
                                overlays.push_toast(
                                    ToastTone::Success,
                                    tr!(cx, "workspace.path_copied"),
                                    None,
                                    cx,
                                );
                            });
                        });
                    })
                    .with_icon(IconName::Copy)
                    .with_debug_selector("sidebar-ws-menu-copy-path"),
                    ContextMenuItem::action(tr!(cx, "workspace.rename"), move |window, cx| {
                        this_rename.update(cx, |this, cx| {
                            this.start_workspace_rename(
                                ws_id_rename.clone(),
                                &ws_name_rename,
                                window,
                                cx,
                            );
                        });
                    })
                    .with_icon(IconName::Pencil)
                    .with_debug_selector("sidebar-ws-menu-rename"),
                    ContextMenuItem::action(tr!(cx, "workspace.settings"), move |_window, cx| {
                        this_settings.update(cx, |this, cx| {
                            this.overlays.update(cx, |overlays, cx| {
                                overlays.open_workspace_settings(ws_id_settings.clone(), cx);
                            });
                        });
                    })
                    .with_icon(IconName::Settings)
                    .with_debug_selector("sidebar-ws-menu-settings"),
                    ContextMenuItem::Separator,
                    ContextMenuItem::action(
                        tr!(cx, "workspace.hibernate_all"),
                        move |_window, cx| {
                            this_hib_all.update(cx, |this, cx| {
                                this.request_hibernate_workspace_chats(
                                    ws_id_hib.clone(),
                                    ws_name_hib.clone(),
                                    cx,
                                );
                            });
                        },
                    )
                    .with_icon(IconName::Moon)
                    .with_debug_selector("sidebar-ws-menu-hibernate-all")
                    .disabled(non_hibernated_count == 0),
                    ContextMenuItem::action(tr!(cx, "workspace.close_all"), move |_window, cx| {
                        this_close_all.update(cx, |this, cx| {
                            this.request_close_workspace_tabs(
                                ws_id_close.clone(),
                                ws_name_close.clone(),
                                cx,
                            );
                        });
                    })
                    .with_icon(IconName::X)
                    .with_debug_selector("sidebar-ws-menu-close-all")
                    .disabled(open_count == 0),
                    ContextMenuItem::Separator,
                    ContextMenuItem::action(tr!(cx, "common.delete"), move |_window, cx| {
                        this_del.update(cx, |this, cx| {
                            this.overlays.update(cx, |overlays, cx| {
                                overlays.confirm_delete_workspace(
                                    ws_id_del.clone(),
                                    ws_name_del.clone(),
                                    cx,
                                );
                            });
                        });
                    })
                    .with_icon(IconName::Trash)
                    .with_debug_selector("sidebar-ws-menu-delete")
                    .danger(),
                ]);

                ("sidebar-ws-context-menu", *anchor, items)
            }
            SidebarContextMenu::NewTab {
                workspace_id,
                anchor,
            } => {
                let this_create_chat = cx.entity().clone();
                let ws_id_chat = workspace_id.clone();

                let mut items = vec![
                    ContextMenuItem::action(
                        tr!(cx, "workspace.new_chat_tab"),
                        move |_window, cx| {
                            this_create_chat.update(cx, |this, cx| {
                                this.create_chat_or_prompt_workspace(
                                    Some(ws_id_chat.clone()),
                                    None,
                                    cx,
                                );
                            });
                        },
                    )
                    .with_icon(IconName::Plus)
                    .with_debug_selector("sidebar-new-tab-chat"),
                ];

                let default_profile = self
                    .last_slice
                    .default_terminal_profile_id
                    .as_ref()
                    .and_then(|id| {
                        self.last_slice
                            .terminal_profiles
                            .iter()
                            .find(|profile| &profile.id == id)
                    })
                    .or_else(|| {
                        self.last_slice
                            .terminal_profiles
                            .iter()
                            .find(|profile| !profile.hidden)
                    })
                    .or_else(|| self.last_slice.terminal_profiles.first());

                if let Some(profile) = default_profile {
                    let this_create_term = cx.entity().clone();
                    let ws_id_term = workspace_id.clone();
                    let profile_id = profile.id.clone();
                    let icon = terminal_profile_icon(Some(profile.icon));

                    items.push(
                        ContextMenuItem::action(profile.name.clone(), move |_window, cx| {
                            this_create_term.update(cx, |this, cx| {
                                this.create_terminal_or_prompt_workspace(
                                    Some(ws_id_term.clone()),
                                    Some(profile_id.clone()),
                                    cx,
                                );
                            });
                        })
                        .with_icon(icon)
                        .with_badge(tr!(cx, "workspace.default_badge"))
                        .with_debug_selector(format!(
                            "sidebar-new-tab-terminal:{}",
                            profile.id.as_str()
                        )),
                    );
                } else {
                    let this_create_term = cx.entity().clone();
                    let ws_id_term = workspace_id.clone();

                    items.push(
                        ContextMenuItem::action(
                            tr!(cx, "terminal.default_title"),
                            move |_window, cx| {
                                this_create_term.update(cx, |this, cx| {
                                    this.create_terminal_or_prompt_workspace(
                                        Some(ws_id_term.clone()),
                                        None,
                                        cx,
                                    );
                                });
                            },
                        )
                        .with_icon(IconName::Terminal)
                        .with_debug_selector("sidebar-new-tab-terminal-default"),
                    );
                }

                items.push(ContextMenuItem::Separator);

                let overlays_manage = self.overlays.clone();

                items.push(
                    ContextMenuItem::action(
                        tr!(cx, "workspace.manage_terminal_profiles"),
                        move |_window, cx| {
                            overlays_manage.update(cx, |overlays, cx| {
                                overlays.open_terminal_settings(cx);
                            });
                        },
                    )
                    .with_icon(IconName::Settings)
                    .with_debug_selector("sidebar-new-tab-manage-terminals"),
                );

                ("sidebar-new-tab-menu", *anchor, items)
            }
        };

        let context_menu = match anchor {
            SidebarMenuAnchor::Cursor(pos) => ContextMenu::new(id, pos, items),
            SidebarMenuAnchor::Button(bounds) => ContextMenu::attached(
                id,
                bounds,
                Anchor::BottomLeft,
                Anchor::TopLeft,
                point(px(0.0), px(4.0)),
                items,
            ),
        };

        Some(
            context_menu
                .open(is_open)
                .transition_key(self.context_menu.open_epoch())
                .on_dismiss(move |_window, cx| {
                    this_dismiss.update(cx, |this, cx| {
                        this.context_menu.close(
                            OverlayMotion::POPOVER_EXIT_DURATION,
                            |this| &mut this.context_menu,
                            cx,
                        );
                    });
                }),
        )
    }
}

impl Render for SidebarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

        let theme = cx.theme();
        let palette = sidebar_row_palette(theme);
        let hover_surface = palette.hover_surface;
        let current_ms = now_ms();
        let overlays_settings = self.overlays.clone();

        let new_chat_bg = if theme.is_dark() {
            theme.bg_control
        } else {
            theme.bg_panel
        };

        let new_chat_hover_bg = if theme.is_dark() {
            theme.bg_control_hover
        } else {
            palette.hover_surface
        };

        let section_key = workspaces_section_key();
        let section_open = self.disclosures.is_open(&section_key);
        let section_mounted = self.disclosures.is_mounted(&section_key);
        let section_initial_open = self.disclosures.initial_open(&section_key);

        let mut list_content = div().flex().flex_col().w_full();

        if section_mounted {
            let mut section_body = div()
                .relative()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .pb(px(12.0))
                .w_full();

            if self.last_slice.workspaces.is_empty() {
                section_body = section_body.child(
                    div()
                        .px(px(8.0))
                        .py(px(6.0))
                        .text_size(px(12.0))
                        .text_color(theme.fg_muted.opacity(0.65))
                        .child(tr!(cx, "settings.workspaces_empty")),
                );
            } else {
                for (ws_index, workspace) in self.last_slice.workspaces.iter().enumerate() {
                    let collapsed = self
                        .last_slice
                        .collapsed_workspaces
                        .iter()
                        .any(|id| id == &workspace.id);

                    let ws_tabs = workspace_tabs_from_slice(&self.last_slice, &workspace.id);

                    section_body = section_body.child(self.render_workspace_group(
                        workspace, ws_index, &ws_tabs, collapsed, current_ms, &palette, cx,
                    ));
                }
            }

            if !section_open {
                section_body = section_body.child(div().absolute().inset_0().occlude());
            }

            list_content = list_content.child(
                div()
                    .w_full()
                    .debug_selector(|| "sidebar-workspaces-reveal".to_string())
                    .child(
                        CollapsibleReveal::new(
                            "sidebar-workspaces-reveal",
                            section_open,
                            section_body,
                        )
                        .initial_open(section_initial_open),
                    ),
            );
        }

        let feed_selected = self.last_slice.active_surface == ActiveSurface::Feed;

        let feed_needs_you_count = self
            .last_slice
            .chats
            .iter()
            .filter(|c| {
                let is_working = is_chat_busy(c)
                    || c.activity.active_subagent_count > 0
                    || c.activity.active_background_task_count > 0;

                c.phase == ChatPhase::AwaitingPermission
                    || c.activity.pending_blocker_title.is_some()
                    || (!is_working && c.activity.plan_artifact_awaiting_review)
            })
            .count();

        let feed_unread_count = self
            .last_slice
            .chats
            .iter()
            .filter(|c| c.activity.has_unread)
            .count();

        let store_feed = self.store.clone();

        let mut feed_row = div()
            .id("sidebar-feed-nav")
            .debug_selector(|| "sidebar-feed-nav".to_string())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .h(px(30.0))
            .px(px(10.0))
            .rounded(px(8.0))
            .bg(if feed_selected {
                palette.selected_surface
            } else {
                Hsla::transparent_black()
            })
            .text_size(px(13.0))
            .font_weight(if feed_selected {
                FontWeight::MEDIUM
            } else {
                FontWeight::NORMAL
            })
            .text_color(if feed_selected {
                theme.fg_primary
            } else {
                theme.fg_secondary
            })
            .cursor_pointer()
            .hover(move |style| style.bg(hover_surface))
            .on_click(move |_event, _window, cx| {
                store_feed.update(cx, |store, cx| {
                    store.set_surface(ActiveSurface::Feed, cx);
                });
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        Icon::new(IconName::Layers)
                            .size(px(14.5))
                            .color(if feed_selected {
                                theme.accent
                            } else {
                                theme.fg_muted
                            }),
                    )
                    .child(tr!(cx, "nav.feed")),
            );

        if feed_needs_you_count > 0 {
            feed_row =
                feed_row.child(Badge::new(feed_needs_you_count.to_string()).tone(UiTone::Warn));
        } else if feed_unread_count > 0 {
            feed_row =
                feed_row.child(Badge::new(feed_unread_count.to_string()).tone(UiTone::Accent));
        }

        let mut root = div()
            .flex()
            .flex_col()
            .size_full()
            .px(px(8.0))
            .pb(px(8.0))
            .bg(theme.bg_frame)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .pb(px(8.0))
                    .child(
                        div()
                            .id("sidebar-new-chat")
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .w_full()
                            .h(px(32.0))
                            .px(px(10.0))
                            .rounded(px(8.0))
                            .bg(new_chat_bg)
                            .border_1()
                            .border_color(theme.border_subtle)
                            .shadow(theme.shadow_button.clone())
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .cursor_pointer()
                            .hover(move |style| style.bg(new_chat_hover_bg))
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.create_chat_or_prompt_workspace(None, None, cx);
                            }))
                            .child(
                                Icon::new(IconName::Plus)
                                    .size(px(15.0))
                                    .color(theme.fg_primary),
                            )
                            .child(tr!(cx, "nav.new_chat")),
                    )
                    .child(feed_row),
            )
            .child(div().mx(px(2.0)).h(px(1.0)).bg(theme.border_subtle))
            .child(self.render_workspaces_section_header(cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("sidebar-workspace-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .child(list_content),
                    )
                    .child(Scrollbar::vertical(self.scroll_handle.clone())),
            )
            .child(div().mx(px(2.0)).h(px(1.0)).bg(theme.border_subtle))
            .child({
                let settings_group = SharedString::new_static("nav-settings-btn");
                let fg_muted = theme.fg_muted;
                let fg_primary = theme.fg_primary;

                div().flex().items_center().pt(px(6.0)).child(
                    div()
                        .id("nav-settings")
                        .debug_selector(|| "nav-settings".to_string())
                        .group(settings_group.clone())
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(32.0))
                        .rounded(px(8.0))
                        .bg(Hsla::transparent_black())
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover_surface))
                        .tooltip(tooltip_text(tr!(cx, "nav.settings")))
                        .on_click(move |_event, _window, cx| {
                            overlays_settings.update(cx, |overlays, cx| {
                                overlays.open_settings(cx);
                            });
                        })
                        .child(
                            svg()
                                .path(IconName::Settings.path())
                                .size(px(15.0))
                                .flex_shrink_0()
                                .text_color(fg_muted)
                                .group_hover(settings_group, move |style| {
                                    style.text_color(fg_primary)
                                }),
                        ),
                )
            });

        if let Some(menu) = self.render_context_menu(cx) {
            root = root.child(menu);
        }

        root
    }
}

fn render_chat_trailing_status(
    chat: &ChatSummary,
    relative_time: String,
    cx: &Context<SidebarView>,
) -> AnyElement {
    let theme = cx.theme();

    if chat.hibernated {
        return Icon::new(IconName::Moon)
            .size(px(13.0))
            .color(theme.fg_muted.opacity(0.70))
            .into_any_element();
    }

    let main_loading = is_chat_busy(chat) || chat.activity.active_subagent_count > 0;
    let bg_working_only = !main_loading && chat.activity.active_background_task_count > 0;

    let pending_icon = if chat.phase == ChatPhase::AwaitingPermission
        || chat.activity.pending_blocker_title.is_some()
    {
        Some(IconName::Bell)
    } else if !main_loading && chat.activity.plan_artifact_awaiting_review {
        Some(IconName::FileText)
    } else {
        None
    };

    let resolved = resolve_agent_visual_status(
        pending_icon,
        bg_working_only,
        main_loading,
        chat.activity.has_unread,
        AgentVisualStatus::Idle { icon: None },
    );

    if !matches!(resolved, AgentVisualStatus::Idle { .. }) {
        let icon_color = match resolved {
            AgentVisualStatus::PendingInteraction { .. } => Some(theme.warn),
            AgentVisualStatus::BackgroundWorking => Some(theme.accent),
            AgentVisualStatus::Loading => Some(theme.fg_secondary),
            AgentVisualStatus::Unread => Some(theme.accent),
            _ => None,
        };

        let mut icon = AgentStatusIcon::new(
            SharedString::from(format!("sidebar-chat-status-{}", chat.chat_id.as_str())),
            resolved,
        )
        .size(px(14.0));

        if let Some(color) = icon_color {
            icon = icon.color(color);
        }

        return icon.into_any_element();
    }

    match chat.phase {
        ChatPhase::AuthRequired => Icon::new(IconName::Lock)
            .size(px(14.0))
            .color(theme.warn)
            .into_any_element(),
        ChatPhase::Error => Icon::new(IconName::CircleAlert)
            .size(px(14.0))
            .color(theme.danger)
            .into_any_element(),
        _ => div()
            .debug_selector({
                let chat_id = chat.chat_id.clone();

                move || format!("chat-row-time:{}", chat_id.as_str())
            })
            .text_size(px(11.5))
            .text_color(theme.fg_muted.opacity(0.75))
            .child(relative_time)
            .into_any_element(),
    }
}

fn render_terminal_trailing_status(
    term: &TerminalSummary,
    relative_time: String,
    cx: &Context<SidebarView>,
) -> AnyElement {
    let theme = cx.theme();

    // Status priority: Exited > Spawning/Busy > Hibernated > relative timestamp.
    if let TerminalRuntimeState::Exited(code) = term.state {
        let label = match code {
            Some(c) => format!("{c}"),
            None => "×".to_string(),
        };

        return div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .child(div().size(px(6.0)).rounded_full().bg(theme.warn))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.warn)
                    .child(label),
            )
            .into_any_element();
    }

    if term.state == TerminalRuntimeState::Spawning || term.busy {
        return TerminalCaretIndicator::new(SharedString::from(format!(
            "sidebar-term-caret-{}",
            term.id.as_str()
        )))
        .size(px(14.0))
        .color(theme.accent)
        .into_any_element();
    }

    if term.hibernated {
        return Icon::new(IconName::Moon)
            .size(px(13.0))
            .color(theme.fg_muted.opacity(0.70))
            .into_any_element();
    }

    div()
        .text_size(px(11.5))
        .text_color(theme.fg_muted.opacity(0.75))
        .child(relative_time)
        .into_any_element()
}

fn workspace_tabs_from_slice(
    slice: &SidebarSlice,
    workspace_id: &WorkspaceId,
) -> Vec<WorkspaceTabRef> {
    let mut result = Vec::new();

    let mut append_unique = |tab: WorkspaceTabRef| {
        if !result.contains(&tab) {
            result.push(tab);
        }
    };

    if let Some(ordered) = slice.workspace_tab_order.get(workspace_id) {
        for raw in ordered {
            match WorkspaceTabRef::parse_order_key(raw) {
                WorkspaceTabRef::Chat(id)
                    if slice
                        .chats
                        .iter()
                        .any(|c| c.chat_id == id && &c.workspace_id == workspace_id) =>
                {
                    append_unique(WorkspaceTabRef::Chat(id));
                }
                WorkspaceTabRef::Terminal(id)
                    if slice.terminals.iter().any(|t| {
                        t.id == id && &t.workspace_id == workspace_id && t.is_workspace_tab()
                    }) =>
                {
                    append_unique(WorkspaceTabRef::Terminal(id));
                }
                _ => {}
            }
        }
    }

    for chat in &slice.chats {
        if &chat.workspace_id == workspace_id {
            append_unique(WorkspaceTabRef::Chat(chat.chat_id.clone()));
        }
    }

    for term in &slice.terminals {
        if &term.workspace_id == workspace_id && term.is_workspace_tab() {
            append_unique(WorkspaceTabRef::Terminal(term.id.clone()));
        }
    }

    result
}
