//! Workspace-grouped sidebar pane with `+ New Chat`, collapsible `Workspaces`
//! section header, drag-and-drop workspace & conversation reordering, `NewTabMenu`,
//! full workspace & conversation context menus, inline renaming, and Settings footer.

pub(crate) use self::scrollbar::SidebarScrollbarView;

mod actions;
mod bots_section;
mod context_menus;
mod quota_button;
mod remote_section;
mod row_chrome;
mod row_status;
mod scrollbar;
mod tab_row;
mod token_usage_button;
mod workspace_row;

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    AppContext, Bounds, Context, Entity, EventEmitter, FontWeight, Hsla, InteractiveElement,
    IntoElement, ParentElement, Pixels, Point, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, WeakEntity, Window, WindowControlArea,
    canvas, div, px,
};
use nmd_base::id::{ChatId, DeviceId, TerminalId, WorkspaceId};
use nmd_i18n::{UiLocale, tr};
use nmd_platform::capabilities::capabilities;
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, AnimatedPresence, Badge, CollapsibleReveal,
    CollapsibleSectionHeader, CollapsibleSectionHeaderConfig, Divider, DragPreviewPill, Icon,
    IconButton, IconName, ProviderIcon, ProviderLogo, RenderCounter, SectionHeaderEvent, StyledExt,
    Theme, UiSize, UiTone, h_between, h_stack, v_flex, v_stack,
};

use self::bots_section::SidebarBotsSection;
use self::quota_button::SidebarQuotaButton;
use self::token_usage_button::SidebarTokenUsageButton;
use crate::app_runtime::{DesktopRemotePeerEntry, now_ms};
use crate::app_state::{
    ActiveSurface, AppState, ChatSummary, HostTarget, RemotePeersStore, ResolvedTabSlot,
    SidebarSlice, TerminalSummary, WorkspaceTabRef, next_relative_time_refresh_delay_ms,
    relative_time_bucket, resolve_workspace_tab_slots,
};
use crate::utils::schedule_relative_time_refresh;
use crate::views::app_actions::InlineRenameController;
use crate::views::workspace_icon::WorkspaceIcon;
use crate::views::{ShellOverlayState, WorkspaceView};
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
    Folder {
        temporary: bool,
        pinned: bool,
    },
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
            DraggedPillIcon::Folder { temporary, pinned } => {
                WorkspaceIcon::new(*temporary, *pinned)
                    .size(px(14.0))
                    .color(theme.fg_muted)
                    .cutout_bg(theme.bg_popover)
                    .into_any_element()
            }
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
    RemoteChat {
        host_id: DeviceId,
        chat_id: ChatId,
    },
    RemoteWorkspace {
        host_id: DeviceId,
        workspace_id: WorkspaceId,
    },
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
    RemoteChat {
        host_id: DeviceId,
        chat_id: ChatId,
        display_title: String,
        hibernated: bool,
        anchor: SidebarMenuAnchor,
    },
    RemoteWorkspace {
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        name: String,
        root_path: String,
        anchor: SidebarMenuAnchor,
    },
    RemoteNewTab {
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        anchor: SidebarMenuAnchor,
    },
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
    RemoteChatTabClicked,
    NewChatClicked,
    InlineRenameEnded,
}

pub(crate) struct SidebarView {
    store: Entity<AppState>,
    remote_peers: Entity<RemotePeersStore>,
    remote_peers_rev: u64,
    remote_active_target: HostTarget,
    remote_selected_chat: Option<(DeviceId, ChatId)>,
    remote_sidebar_peers: Vec<DesktopRemotePeerEntry>,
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
    inline_rename: InlineRenameController<SidebarInlineEdit>,
    context_menu: AnimatedPresence<SidebarContextMenu>,
    bots_section: Option<Entity<SidebarBotsSection>>,
    workspaces_header: Entity<CollapsibleSectionHeader>,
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

        let (inline_rename, [rename_sub, rename_blur_sub]) = InlineRenameController::new(
            tr!(cx, "chat.title_placeholder"),
            window,
            cx,
            Self::commit_inline_rename,
            Self::cancel_rename,
        );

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

                this.inline_rename.clear_if(|target| match target {
                    SidebarInlineEdit::Chat(chat_id) => {
                        !next.chats.iter().any(|chat| &chat.chat_id == chat_id)
                    }
                    SidebarInlineEdit::Terminal(terminal_id) => !next
                        .terminals
                        .iter()
                        .any(|term| &term.id == terminal_id && term.is_workspace_tab()),
                    SidebarInlineEdit::Workspace(ws_id) => {
                        !next.workspaces.iter().any(|ws| &ws.id == ws_id)
                    }
                    SidebarInlineEdit::RemoteChat { .. }
                    | SidebarInlineEdit::RemoteWorkspace { .. } => false,
                });

                this.last_slice = next;
                this.sync_bots_section_visibility(cx);

                this.rebuild_workspace_indices();

                this.sync_relative_time_timer(cx);
                cx.notify();
            } else {
                this.last_slice = next;
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            let title = tr!(cx, "workspace.heading");
            let add_tip = tr!(cx, "workspace.add");

            this.workspaces_header.update(cx, |hdr, cx| {
                hdr.set_title(title, cx);
                hdr.set_action_tooltip(Some(add_tip), cx);
            });

            cx.notify();
        });

        let window_visible = store.read(cx).is_window_visible();
        let mut disclosures = AnimatedDisclosureSet::default_open();
        let scroll_handle = ScrollHandle::new();
        let sidebar_entity_id = cx.entity_id();
        let scrollbar =
            cx.new(|cx| SidebarScrollbarView::new(scroll_handle.clone(), sidebar_entity_id, cx));

        let workspaces_header_config =
            CollapsibleSectionHeaderConfig::new("sidebar-workspaces", tr!(cx, "workspace.heading"))
                .action(IconName::Plus, tr!(cx, "workspace.add"))
                .header_selector("sidebar-workspaces-header")
                .toggle_selector("sidebar-workspaces-toggle")
                .action_selector("sidebar-add-workspace");

        let workspaces_header =
            cx.new(|cx| CollapsibleSectionHeader::new(workspaces_header_config, true, cx));
        let quota_button =
            cx.new(|cx| SidebarQuotaButton::new(store.clone(), overlays.clone(), cx));
        let token_usage_button =
            cx.new(|cx| SidebarTokenUsageButton::new(store.clone(), overlays.clone(), cx));

        let header_sub = cx.subscribe_in(
            &workspaces_header,
            window,
            |this, _hdr, event, window, cx| match event {
                SectionHeaderEvent::Toggle => {
                    let now_open = this.disclosures.toggle(
                        WORKSPACES_SECTION_KEY,
                        |this| &mut this.disclosures,
                        |_, _, _| {},
                        cx,
                    );

                    this.workspaces_header.update(cx, |hdr, cx| {
                        hdr.set_open(now_open, cx);
                    });

                    if !now_open && this.inline_rename.is_editing() {
                        this.cancel_rename(window, cx);
                    }

                    this.sync_relative_time_timer(cx);
                    cx.notify();
                }
                SectionHeaderEvent::ActionClicked => {
                    this.overlays.update(cx, |overlays, cx| {
                        overlays.open_add_workspace(cx);
                    });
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

        let remote_peers = store.read(cx).remote_peers_store().clone();

        let (remote_peers_rev, remote_active_target, remote_selected_chat, remote_sidebar_peers) = {
            let rp = remote_peers.read(cx);

            (
                rp.revision(),
                rp.active_target().clone(),
                rp.selected_remote_chat().cloned(),
                rp.snapshot().peers.clone(),
            )
        };

        let show_bots_section =
            should_show_bots_section(last_slice.bots_enabled, &remote_sidebar_peers);

        let bots_section = show_bots_section
            .then(|| cx.new(|cx| SidebarBotsSection::new(store.clone(), overlays.clone(), cx)));

        let remote_peers_sub = cx.observe(&remote_peers, |this, rp, cx| {
            let rp_ref = rp.read(cx);
            let rev = rp_ref.revision();

            if rev == this.remote_peers_rev {
                return;
            }

            this.remote_peers_rev = rev;
            let next_target = rp_ref.active_target();
            let next_selected = rp_ref.selected_remote_chat();
            let next_peers = &rp_ref.snapshot().peers;

            if &this.remote_active_target == next_target
                && this.remote_selected_chat.as_ref() == next_selected
                && this.remote_sidebar_peers.as_slice() == next_peers.as_slice()
            {
                return;
            }

            this.remote_active_target = next_target.clone();
            this.remote_selected_chat = next_selected.cloned();
            this.remote_sidebar_peers = next_peers.clone();
            this.sync_bots_section_visibility(cx);

            this.disclosures.retain(|key| {
                let raw = key.as_ref();

                if let Some(host_id) = raw.strip_prefix("remote-host:") {
                    return this
                        .remote_sidebar_peers
                        .iter()
                        .any(|peer| peer.host_id.as_str() == host_id);
                }

                if let Some(rest) = raw.strip_prefix("remote-ws:") {
                    return rest.split_once(':').is_some_and(|(host_id, ws_id)| {
                        this.remote_sidebar_peers
                            .iter()
                            .find(|peer| peer.host_id.as_str() == host_id)
                            .is_some_and(|peer| {
                                peer.workspaces.is_empty()
                                    || peer.workspaces.iter().any(|ws| ws.id.as_str() == ws_id)
                            })
                    });
                }

                true
            });

            this.inline_rename.clear_if(|target| match target {
                SidebarInlineEdit::RemoteChat { host_id, chat_id } => !this
                    .remote_sidebar_peers
                    .iter()
                    .find(|peer| &peer.host_id == host_id)
                    .is_some_and(|peer| peer.chats.iter().any(|c| &c.chat_id == chat_id)),
                SidebarInlineEdit::RemoteWorkspace {
                    host_id,
                    workspace_id,
                } => !this
                    .remote_sidebar_peers
                    .iter()
                    .find(|peer| &peer.host_id == host_id)
                    .is_some_and(|peer| peer.workspaces.iter().any(|ws| &ws.id == workspace_id)),
                _ => false,
            });

            cx.notify();
        });

        let mut view = Self {
            store,
            remote_peers,
            remote_peers_rev,
            remote_active_target,
            remote_selected_chat,
            remote_sidebar_peers,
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
            inline_rename,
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
                remote_peers_sub,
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

    fn sync_bots_section_visibility(&mut self, cx: &mut Context<Self>) {
        let should_show =
            should_show_bots_section(self.last_slice.bots_enabled, &self.remote_sidebar_peers);

        if should_show && self.bots_section.is_none() {
            let store_handle = self.store.clone();
            let overlays_handle = self.overlays.clone();
            self.bots_section =
                Some(cx.new(|cx| SidebarBotsSection::new(store_handle, overlays_handle, cx)));
        } else if !should_show && self.bots_section.is_some() {
            self.bots_section = None;
        }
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
                self.inline_rename.clear_if(|target| match target {
                    SidebarInlineEdit::Chat(chat_id) => next
                        .chats
                        .iter()
                        .any(|chat| &chat.chat_id == chat_id && &chat.workspace_id == ws_id),
                    SidebarInlineEdit::Terminal(terminal_id) => next
                        .terminals
                        .iter()
                        .any(|term| &term.id == terminal_id && &term.workspace_id == ws_id),
                    SidebarInlineEdit::Workspace(_)
                    | SidebarInlineEdit::RemoteChat { .. }
                    | SidebarInlineEdit::RemoteWorkspace { .. } => false,
                });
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
            let raw = key.as_ref();

            key == &WORKSPACES_SECTION_KEY
                || raw.starts_with("remote-host:")
                || raw.starts_with("remote-ws:")
                || raw
                    .strip_prefix("ws:")
                    .is_some_and(|raw_id| next.workspaces.iter().any(|ws| ws.id.as_str() == raw_id))
        });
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

    pub(crate) fn is_renaming(&self) -> bool {
        self.inline_rename.is_editing()
    }

    pub(crate) fn is_workspaces_section_collapsed(&self) -> bool {
        !self.disclosures.is_open(&WORKSPACES_SECTION_KEY)
    }
}

impl Render for SidebarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.record();
        let theme = cx.theme();
        let hover_surface = theme.sidebar_hover;
        let current_ms = now_ms();
        let overlays_settings = self.overlays.clone();

        let new_chat_selected = self.last_slice.active_surface == ActiveSurface::NewChat;

        let new_chat_bg = if new_chat_selected {
            theme.sidebar_selected
        } else if theme.is_dark() {
            theme.bg_control
        } else {
            theme.bg_panel
        };

        let new_chat_border = if new_chat_selected {
            theme.sidebar_selected_border
        } else {
            theme.border_subtle
        };

        let new_chat_hover_bg = if new_chat_selected {
            theme.sidebar_selected
        } else if theme.is_dark() {
            theme.bg_control_hover
        } else {
            theme.sidebar_hover
        };

        let section_key = WORKSPACES_SECTION_KEY;
        let section_open = self.disclosures.is_open(&section_key);
        let section_mounted = self.disclosures.is_mounted(&section_key);
        let section_initial_open = self.disclosures.initial_open(&section_key);

        let mut list_content = v_flex().w_full().px(px(8.0));

        if let Some(bots_section) = &self.bots_section {
            list_content = list_content
                .child(bots_section.clone())
                .child(div().mx(px(2.0)).my(px(4.0)).child(Divider::horizontal()));
        }

        list_content = list_content.child(self.workspaces_header.clone());

        if section_mounted {
            let mut section_body = v_stack(6.0).relative().pb(px(12.0)).w_full();

            if self.last_slice.workspaces.is_empty() {
                section_body = section_body.child(
                    div()
                        .pad_xy(8.0, 6.0)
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
                        workspace, ws_index, ws_tabs, collapsed, current_ms, cx,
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

        for remote_section in self.render_remote_peers_sections(current_ms, cx) {
            list_content = list_content.child(remote_section);
        }

        let feed_selected = self.last_slice.active_surface == ActiveSurface::Feed;
        let feed_badges = self.last_slice.feed_badges;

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
                theme.sidebar_selected
            } else {
                Hsla::transparent_black()
            })
            .text_size(px(13.0))
            .font_weight(FontWeight::NORMAL)
            .text_color(if feed_selected {
                theme.fg_primary
            } else {
                theme.fg_secondary
            })
            .cursor_pointer()
            .hover(move |style| style.bg(hover_surface))
            .on_click(move |_event, _window, cx| {
                let remote_peers = store_feed.read(cx).remote_peers_store().clone();
                remote_peers.update(cx, |rp, cx| {
                    rp.set_active_target(HostTarget::Local, cx);
                });
                store_feed.update(cx, |store, cx| {
                    store.set_surface(ActiveSurface::Feed, cx);
                });
            })
            .child(
                h_stack(8.0)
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

        if feed_badges.needs_you > 0 {
            feed_row =
                feed_row.child(Badge::new(feed_badges.needs_you.to_string()).tone(UiTone::Warn));
        } else if feed_badges.unread > 0 {
            feed_row =
                feed_row.child(Badge::new(feed_badges.unread.to_string()).tone(UiTone::Accent));
        }

        let mut titlebar_spacer = div().w_full().h(px(TITLEBAR_HEIGHT)).flex_shrink_0();

        if capabilities().uses_custom_titlebar_chrome {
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

        let mut root = v_flex()
            .relative()
            .size_full()
            .pb(px(8.0))
            .bg(theme.bg_frame)
            .child(root_origin_probe)
            .child(titlebar_spacer)
            .child(
                v_stack(4.0)
                    .px(px(8.0))
                    .pb(px(8.0))
                    .child(
                        h_stack(8.0)
                            .id("sidebar-new-chat")
                            .debug_selector(|| "sidebar-new-chat".to_string())
                            .w_full()
                            .h(px(32.0))
                            .px(px(10.0))
                            .surface(8.0, new_chat_border, new_chat_bg)
                            .shadow(theme.shadow_button.clone())
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .cursor_pointer()
                            .hover(move |style| style.bg(new_chat_hover_bg))
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                let remote_peers = this.store.read(cx).remote_peers_store().clone();
                                remote_peers.update(cx, |rp, cx| {
                                    rp.set_active_target(HostTarget::Local, cx);
                                });
                                this.store.update(cx, |store, cx| {
                                    store.set_surface(ActiveSurface::NewChat, cx);
                                });
                                cx.emit(SidebarEvent::NewChatClicked);
                            }))
                            .child(Icon::new(IconName::Plus).size(px(15.0)).color(
                                if new_chat_selected {
                                    theme.accent
                                } else {
                                    theme.fg_primary
                                },
                            ))
                            .child(tr!(cx, "nav.new_chat")),
                    )
                    .child(feed_row),
            )
            .child(div().mx(px(10.0)).child(Divider::horizontal()))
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
            .child(div().mx(px(10.0)).child(Divider::horizontal()))
            .child(
                h_between()
                    .px(px(8.0))
                    .pt(px(6.0))
                    .child(
                        IconButton::new("nav-settings", IconName::Settings)
                            .debug_selector(|| "nav-settings".to_string())
                            .size(UiSize::Md)
                            .ghost()
                            .hover_bg(hover_surface)
                            .tooltip_text(tr!(cx, "nav.settings"))
                            .on_click(move |_event, _window, cx| {
                                overlays_settings.update(cx, |overlays, cx| {
                                    overlays.open_settings(cx);
                                });
                            }),
                    )
                    .child(
                        h_stack(4.0)
                            .child(self.token_usage_button.clone())
                            .child(self.quota_button.clone()),
                    ),
            );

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
fn should_show_bots_section(local_bots_enabled: bool, peers: &[DesktopRemotePeerEntry]) -> bool {
    local_bots_enabled || peers.iter().any(|p| p.bots_enabled && !p.bots.is_empty())
}

fn sidebar_slices_visually_equal(a: &SidebarSlice, b: &SidebarSlice, current_ms: u64) -> bool {
    a.active_surface == b.active_surface
        && a.bots_enabled == b.bots_enabled
        && a.active_workspace_id == b.active_workspace_id
        && a.active_chat_id == b.active_chat_id
        && a.active_terminal_id == b.active_terminal_id
        && a.default_provider_id == b.default_provider_id
        && a.default_terminal_profile_id == b.default_terminal_profile_id
        && a.collapsed_workspaces == b.collapsed_workspaces
        && a.workspace_tab_order == b.workspace_tab_order
        && a.workspaces == b.workspaces
        && a.feed_badges == b.feed_badges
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
