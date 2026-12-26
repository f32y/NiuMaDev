//! Workspace-grouped sidebar pane with `+ New Chat`, collapsible `Workspaces`
//! section header, drag-and-drop workspace & conversation reordering, `NewTabMenu`,
//! full workspace & conversation context menus, inline renaming, and Settings footer.

pub(crate) use self::scrollbar::SidebarScrollbarView;

mod actions;
mod bots_section;
mod context_menus;
mod quota_button;
mod rows;
mod scrollbar;
mod section_header;
mod token_usage_button;

use std::cell::Cell;
use std::rc::Rc;

#[cfg(test)]
use gpui::App;
use gpui::{
    AppContext, Bounds, Context, Entity, EventEmitter, Focusable, FontWeight, Hsla,
    InteractiveElement, IntoElement, ParentElement, Pixels, Point, Render, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Task, WeakEntity, Window,
    WindowControlArea, canvas, div, hsla, px, svg,
};
use nmd_app_core::LifecycleRequest;
use nmd_base::id::{ChatId, TerminalId, WorkspaceId};
use nmd_i18n::tr;
use nmd_protocol::chat::ChatPhase;
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, AnimatedPresence, Badge, CollapsibleReveal,
    DragPreviewPill, Icon, IconName, ProviderIcon, ProviderLogo, RenderCounter, TextInputEvent,
    TextInputView, Theme, UiTone, blend_hsla, hex_hsla, tooltip_text,
};

use self::bots_section::SidebarBotsSection;
use self::quota_button::SidebarQuotaButton;
use self::section_header::{WorkspacesHeaderEvent, WorkspacesSectionHeader};
use self::token_usage_button::SidebarTokenUsageButton;
use super::settings_helpers::observe_theme_locale;
use super::{ShellOverlayState, WorkspaceView};
use crate::app_runtime::now_ms;
use crate::app_state::{
    ActiveSurface, AppState, ChatSummary, ResolvedTabSlot, SidebarSlice, TerminalSummary,
    WorkspaceTabRef, is_chat_busy, next_relative_time_refresh_delay_ms, relative_time_bucket,
    resolve_workspace_tab_slots,
};
use crate::utils::schedule_relative_time_refresh;
use crate::window::TITLEBAR_HEIGHT;

#[derive(Clone, Debug)]
pub(super) struct DraggedWorkspace {
    pub(super) workspace_id: WorkspaceId,
    pub(super) name: String,
    pub(super) index: usize,
    pub(super) pinned: bool,
}

#[derive(Clone, Debug)]
pub(super) enum DraggedPillIcon {
    Folder,
    Chat {
        provider_logo: Option<ProviderLogo>,
        provider_accent: Option<String>,
    },
    Terminal(IconName),
}

#[derive(Clone, Debug)]
pub(super) struct DraggedWorkspaceTab {
    pub(super) tab: WorkspaceTabRef,
    pub(super) workspace_id: WorkspaceId,
    pub(super) title: String,
    pub(super) icon: DraggedPillIcon,
    pub(super) index: usize,
    pub(super) pinned: bool,
}

pub(super) struct DraggedSidebarPillPreview {
    pub(super) title: String,
    pub(super) icon: DraggedPillIcon,
    pub(super) max_width: Option<Pixels>,
    pub(super) cursor_offset: Point<Pixels>,
}

impl Render for DraggedSidebarPillPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        let leading_icon = match &self.icon {
            DraggedPillIcon::Folder => Icon::new(IconName::Folder)
                .size(px(14.0))
                .color(theme.fg_muted)
                .into_any_element(),
            DraggedPillIcon::Chat {
                provider_logo,
                provider_accent,
            } => ProviderIcon::new(*provider_logo)
                .size(px(13.0))
                .color(theme.fg_secondary)
                .accent_css(provider_accent.as_deref())
                .into_any_element(),
            DraggedPillIcon::Terminal(icon_name) => Icon::new(*icon_name)
                .size(px(13.0))
                .color(theme.fg_secondary)
                .into_any_element(),
        };

        let mut pill = DragPreviewPill::new(self.title.clone())
            .leading(leading_icon)
            .cursor_offset(self.cursor_offset);

        if let Some(max_w) = self.max_width {
            pill = pill.max_width(max_w);
        }

        pill
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SidebarInlineEdit {
    Chat(ChatId),
    Terminal(TerminalId),
    Workspace(WorkspaceId),
}

#[derive(Clone, Copy, Debug)]
pub(super) enum SidebarMenuAnchor {
    Cursor(Point<Pixels>),
    Button(Bounds<Pixels>),
}

#[derive(Clone, Debug)]
pub(super) enum SidebarContextMenu {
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

pub(super) struct SidebarRowPalette {
    pub(super) hover_surface: Hsla,
    pub(super) selected_surface: Hsla,
    pub(super) selected_border: Hsla,
    pub(super) action_hover_bg: Hsla,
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

const WORKSPACES_SECTION_KEY: SharedString = SharedString::new_static("workspaces-section");

/// Left inset applied to workspace tab rows so the row background pill starts just
/// before the indented title (8px folder padding + 16px folder icon + 6px gap = 30px
/// title origin, split into 20px body indent + 1px border + 9px inner padding).
pub(super) const WORKSPACE_TAB_BODY_INDENT: f32 = 20.0;

pub(super) fn workspace_disclosure_key(workspace_id: &WorkspaceId) -> SharedString {
    SharedString::from(format!("ws:{}", workspace_id.as_str()))
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum SidebarEvent {
    ChatTabClicked,
    InlineRenameEnded,
}

pub(crate) struct SidebarView {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    workspace: WeakEntity<WorkspaceView>,
    last_slice: SidebarSlice,
    last_data_revision: u64,
    resolved_workspace_tabs: Vec<Vec<ResolvedTabSlot>>,
    scroll_handle: ScrollHandle,
    scrollbar: Entity<SidebarScrollbarView>,
    root_top: Rc<Cell<f32>>,
    last_scrollbar_sync: Rc<Cell<(u32, u32, u32, u32)>>,
    disclosures: AnimatedDisclosureSet,
    editing_target: Option<SidebarInlineEdit>,
    rename_input: Entity<TextInputView>,
    context_menu: AnimatedPresence<SidebarContextMenu>,
    bots_section: Entity<SidebarBotsSection>,
    workspaces_header: Entity<WorkspacesSectionHeader>,
    quota_button: Entity<SidebarQuotaButton>,
    token_usage_button: Entity<SidebarTokenUsageButton>,
    window_visible: bool,
    relative_time_task: Option<Task<()>>,
    render_count: RenderCounter,
    _subscriptions: Vec<Subscription>,
}

impl SidebarView {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        workspace: WeakEntity<WorkspaceView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (last_slice, last_data_revision) = {
            let s = store.read(cx);
            (s.sidebar_slice(), s.data_revision())
        };

        let rename_input = cx.new(|cx| {
            TextInputView::new(cx)
                .inline()
                .placeholder(tr!(cx, "chat.title_placeholder"))
        });
        let rename_focus = rename_input.read(cx).focus_handle(cx);

        let store_sub = cx.observe(&store, |this, store, cx| {
            let s = store.read(cx);
            let data_rev = s.data_revision();

            if data_rev == this.last_data_revision {
                return;
            }

            this.last_data_revision = data_rev;
            let next = s.sidebar_slice();
            let current_ms = now_ms();

            if !sidebar_slices_visually_equal(&this.last_slice, &next, current_ms) {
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
                this.rebuild_workspace_indices();

                this.sync_relative_time_timer(cx);
                cx.notify();
            } else {
                this.last_slice = next;
            }
        });

        let [theme_sub, locale_sub] = observe_theme_locale(cx);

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
        let scroll_handle = ScrollHandle::new();
        let sidebar_entity_id = cx.entity_id();
        let scrollbar =
            cx.new(|cx| SidebarScrollbarView::new(scroll_handle.clone(), sidebar_entity_id, cx));

        let bots_section =
            cx.new(|cx| SidebarBotsSection::new(store.clone(), overlays.clone(), cx));
        let workspaces_header =
            cx.new(|cx| WorkspacesSectionHeader::new(overlays.clone(), true, cx));
        let quota_button =
            cx.new(|cx| SidebarQuotaButton::new(store.clone(), overlays.clone(), cx));
        let token_usage_button =
            cx.new(|cx| SidebarTokenUsageButton::new(store.clone(), overlays.clone(), cx));

        let header_sub = cx.subscribe_in(
            &workspaces_header,
            window,
            |this, _hdr, event, window, cx| match event {
                WorkspacesHeaderEvent::ToggleSection => {
                    let now_open = this.disclosures.toggle(
                        WORKSPACES_SECTION_KEY,
                        |this| &mut this.disclosures,
                        |_, _, _| {},
                        cx,
                    );

                    this.workspaces_header.update(cx, |hdr, cx| {
                        hdr.set_section_open(now_open, cx);
                    });

                    if !now_open && this.editing_target.is_some() {
                        this.cancel_rename(window, cx);
                    }

                    this.sync_relative_time_timer(cx);
                    cx.notify();
                }
            },
        );

        for ws_id in &last_slice.collapsed_workspaces {
            disclosures.close_immediately(&workspace_disclosure_key(ws_id));
        }

        let window_runtime = store.read(cx).window_runtime().clone();

        let window_runtime_sub = cx.observe(&window_runtime, |this, rt, cx| {
            let visible = rt.read(cx).window_visible();

            if this.window_visible == visible {
                return;
            }

            this.window_visible = visible;

            if !visible {
                this.workspaces_header
                    .update(cx, |hdr, cx| hdr.clear_hover(cx));
            }

            this.sync_relative_time_timer(cx);

            if visible {
                cx.notify();
            }
        });

        let mut view = Self {
            store,
            overlays,
            workspace,
            last_slice,
            last_data_revision,
            resolved_workspace_tabs: Vec::new(),
            scroll_handle,
            scrollbar,
            root_top: Rc::new(Cell::new(0.0)),
            last_scrollbar_sync: Rc::new(Cell::new((u32::MAX, u32::MAX, u32::MAX, u32::MAX))),
            disclosures,
            editing_target: None,
            rename_input,
            context_menu: AnimatedPresence::closed(),
            bots_section,
            workspaces_header,
            quota_button,
            token_usage_button,
            window_visible,
            relative_time_task: None,
            render_count: RenderCounter::new(),
            _subscriptions: vec![
                store_sub,
                window_runtime_sub,
                theme_sub,
                locale_sub,
                rename_sub,
                rename_blur_sub,
                header_sub,
            ],
        };
        view.rebuild_workspace_indices();
        view.sync_relative_time_timer(cx);

        view
    }

    fn rebuild_workspace_indices(&mut self) {
        self.resolved_workspace_tabs.clear();
        self.resolved_workspace_tabs
            .reserve(self.last_slice.workspaces.len());

        for workspace in &self.last_slice.workspaces {
            let tabs = resolve_workspace_tab_slots(
                &workspace.id,
                &self.last_slice.workspace_tab_order,
                &self.last_slice.chats,
                &self.last_slice.terminals,
            );
            self.resolved_workspace_tabs.push(tabs);
        }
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
            key == &WORKSPACES_SECTION_KEY
                || key
                    .as_ref()
                    .strip_prefix("ws:")
                    .is_some_and(|raw_id| next.workspaces.iter().any(|ws| ws.id.as_str() == raw_id))
        });
    }

    #[cfg(test)]
    pub(crate) fn is_workspaces_header_hovered(&self, cx: &App) -> bool {
        self.workspaces_header.read(cx).is_hovered()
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
            .filter_map(|chat| chat.last_activity_at_ms)
            .map(|ts| next_relative_time_refresh_delay_ms(ts, current_ms));

        let Some(delay_ms) = chat_delays.min() else {
            return;
        };

        self.relative_time_task = Some(schedule_relative_time_refresh(delay_ms, cx, |this, cx| {
            this.relative_time_task = None;
            if !this.window_visible {
                return;
            }
            this.sync_relative_time_timer(cx);
            cx.notify();
        }));
    }

    pub(crate) fn scrollbar_view(&self) -> &Entity<SidebarScrollbarView> {
        &self.scrollbar
    }

    #[cfg(test)]
    pub(crate) fn render_count(&self) -> usize {
        self.render_count.get()
    }

    #[cfg(test)]
    pub(crate) fn scroll_offset_y(&self) -> f32 {
        f32::from(self.scroll_handle.offset().y)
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
        !self.disclosures.is_open(&WORKSPACES_SECTION_KEY)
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
}

impl Render for SidebarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.record();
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

        let section_key = WORKSPACES_SECTION_KEY;
        let section_open = self.disclosures.is_open(&section_key);
        let section_mounted = self.disclosures.is_mounted(&section_key);
        let section_initial_open = self.disclosures.initial_open(&section_key);
        let mut list_content = div().flex().flex_col().w_full().px(px(8.0));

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

                    let ws_tabs = self
                        .resolved_workspace_tabs
                        .get(ws_index)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);

                    section_body = section_body.child(self.render_workspace_group(
                        workspace, ws_index, ws_tabs, collapsed, current_ms, &palette, cx,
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

        let mut titlebar_spacer = div().w_full().h(px(TITLEBAR_HEIGHT)).flex_shrink_0();

        if cfg!(any(target_os = "macos", target_os = "windows")) {
            titlebar_spacer = titlebar_spacer.window_control_area(WindowControlArea::Drag);
        }

        let root_top = Rc::clone(&self.root_top);
        let root_top_capture = Rc::clone(&self.root_top);

        let root_origin_probe = canvas(
            move |bounds, _window, _cx| {
                root_top_capture.set(f32::from(bounds.origin.y));
            },
            |_bounds, (), _window, _cx| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size(px(0.0));

        let scrollbar_for_sync = self.scrollbar.clone();
        let scroll_handle_for_sync = self.scroll_handle.clone();
        let last_sb_sync = Rc::clone(&self.last_scrollbar_sync);

        let scrollbar_viewport_probe = canvas(
            move |bounds, _window, cx| {
                let rel_top = (f32::from(bounds.origin.y) - root_top.get()).max(0.0);
                let height = f32::from(bounds.size.height).max(0.0);
                let offset_y = f32::from(scroll_handle_for_sync.offset().y);
                let max_offset_y = f32::from(scroll_handle_for_sync.max_offset().y);

                let sample = (
                    (offset_y + 0.0).to_bits(),
                    (max_offset_y + 0.0).to_bits(),
                    (rel_top + 0.0).to_bits(),
                    (height + 0.0).to_bits(),
                );

                if last_sb_sync.get() != sample {
                    last_sb_sync.set(sample);
                    let scrollbar = scrollbar_for_sync.clone();

                    cx.defer(move |cx| {
                        scrollbar.update(cx, |sb, cx| {
                            sb.sync_viewport(px(rel_top), px(height), cx);
                        });
                    });
                }
            },
            |_bounds, (), _window, _cx| {},
        )
        .absolute()
        .inset_0();

        let mut root = div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .pb(px(8.0))
            .bg(theme.bg_frame)
            .child(root_origin_probe)
            .child(titlebar_spacer)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .px(px(8.0))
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
                            .on_click(cx.listener(|this, _event, window, cx| {
                                this.dispatch_lifecycle(
                                    LifecycleRequest::CreateChat {
                                        workspace_id: None,
                                        provider_id: None,
                                    },
                                    Some(window),
                                    cx,
                                );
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
            .child(div().mx(px(10.0)).h(px(1.0)).bg(theme.border_subtle))
            .child(self.bots_section.clone())
            .child(div().mx(px(10.0)).h(px(1.0)).bg(theme.border_subtle))
            .child(
                div()
                    .w_full()
                    .px(px(8.0))
                    .child(self.workspaces_header.clone()),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        div()
                            .id("sidebar-workspace-scroll")
                            .debug_selector(|| "sidebar-workspace-scroll".to_string())
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .child(list_content),
                    )
                    .child(scrollbar_viewport_probe),
            )
            .child(div().mx(px(10.0)).h(px(1.0)).bg(theme.border_subtle))
            .child({
                let settings_group = SharedString::new_static("nav-settings-btn");
                let fg_muted = theme.fg_muted;
                let fg_primary = theme.fg_primary;

                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(8.0))
                    .pt(px(6.0))
                    .child(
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
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(self.token_usage_button.clone())
                            .child(self.quota_button.clone()),
                    )
            });

        if let Some(menu) = self.render_context_menu(cx) {
            root = root.child(menu);
        }

        root
    }
}

/// Compares two `SidebarSlice` snapshots strictly on fields rendered by `SidebarView`,
/// ignoring volatile fields like streaming previews, plan step counts, changed file counts,
/// terminal CWD/grid dimensions, and sub-bucket millisecond timestamp churn that cannot change
/// sidebar pixels.
fn sidebar_slices_visually_equal(a: &SidebarSlice, b: &SidebarSlice, current_ms: u64) -> bool {
    a.active_surface == b.active_surface
        && a.active_workspace_id == b.active_workspace_id
        && a.active_chat_id == b.active_chat_id
        && a.active_terminal_id == b.active_terminal_id
        && a.default_provider_id == b.default_provider_id
        && a.default_terminal_profile_id == b.default_terminal_profile_id
        && a.collapsed_workspaces == b.collapsed_workspaces
        && a.workspace_tab_order == b.workspace_tab_order
        && a.workspaces == b.workspaces
        && a.providers == b.providers
        && a.terminal_profiles == b.terminal_profiles
        && a.chats.len() == b.chats.len()
        && a.terminals.len() == b.terminals.len()
        && a.chats
            .iter()
            .zip(b.chats.iter())
            .all(|(lhs, rhs)| sidebar_chat_visually_equal(lhs, rhs, current_ms))
        && a.terminals
            .iter()
            .zip(b.terminals.iter())
            .all(|(lhs, rhs)| sidebar_terminal_visually_equal(lhs, rhs))
}

impl EventEmitter<SidebarEvent> for SidebarView {}

fn sidebar_chat_visually_equal(a: &ChatSummary, b: &ChatSummary, current_ms: u64) -> bool {
    a.chat_id == b.chat_id
        && a.workspace_id == b.workspace_id
        && a.provider_id == b.provider_id
        && a.provider_type == b.provider_type
        && a.title == b.title
        && a.hibernated == b.hibernated
        && a.phase == b.phase
        && a.last_activity_at_ms
            .map(|ts| relative_time_bucket(ts, current_ms))
            == b.last_activity_at_ms
                .map(|ts| relative_time_bucket(ts, current_ms))
        && a.parent_chat_id.is_some() == b.parent_chat_id.is_some()
        && a.has_external_update == b.has_external_update
        && (a.activity.active_subagent_count > 0) == (b.activity.active_subagent_count > 0)
        && (a.activity.active_background_task_count > 0)
            == (b.activity.active_background_task_count > 0)
        && a.activity.pending_blocker_title.is_some() == b.activity.pending_blocker_title.is_some()
        && a.activity.plan_artifact_awaiting_review == b.activity.plan_artifact_awaiting_review
        && a.activity.has_unread == b.activity.has_unread
}

fn sidebar_terminal_visually_equal(a: &TerminalSummary, b: &TerminalSummary) -> bool {
    a.id == b.id
        && a.workspace_id == b.workspace_id
        && a.profile_id == b.profile_id
        && a.title == b.title
        && a.custom_title == b.custom_title
        && a.hibernated == b.hibernated
        && a.state == b.state
        && a.busy == b.busy
}
