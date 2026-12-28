//! Isolated sidebar `Bots` section observing only `bots_revision`, active chat selection,
//! and Bot chat list summaries so Bot catalog updates never redraw the Workspaces tree.
//!
//! Shares `CollapsibleSectionHeader`, `AnimatedDisclosureSet`, `Theme::sidebar_*` row tokens,
//! gradient hover action strips, and right-click context menus with the Workspaces tree.

use std::sync::Arc;

use gpui::prelude::FluentBuilder;
use gpui::{
    Anchor, AppContext, Context, Div, Entity, FontWeight, Hsla, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, ParentElement, Render, SharedString, StatefulInteractiveElement,
    Styled, Subscription, Window, div, point, px,
};
use nmd_app_core::LifecycleRequest;
use nmd_base::id::{BotId, ChatId};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::bot::{BotCatalogSnapshot, BotSummary};
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, AnimatedPresence, Badge, CollapsibleReveal,
    CollapsibleSectionHeader, CollapsibleSectionHeaderConfig, ContextMenu, ContextMenuItem,
    DotPulseSpinner, Icon, IconName, MenuTrigger, OverlayMotion, SectionHeaderEvent, StyledExt,
    Theme, UiTone, center_box, h_stack, render_rotating_chevron, text_el, tooltip_text, v_flex,
    v_stack,
};

use crate::app_state::{ActiveSurface, AppState, display_chat_title};
use crate::views::ShellOverlayState;
use crate::views::app_actions::{AppActions, open_bot_home_dir};
use crate::views::bot_panel::render_bot_avatar;
use crate::views::sidebar_view::row_chrome::{
    sidebar_action_icon_button, sidebar_hover_actions_strip,
};
use crate::views::sidebar_view::{SidebarMenuAnchor, WORKSPACE_TAB_BODY_INDENT};

const BOTS_SECTION_KEY: SharedString = SharedString::new_static("bots-section");

fn bot_disclosure_key(bot_id: &BotId) -> SharedString {
    SharedString::from(format!("bot:{}", bot_id.as_str()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BotChatRowModel {
    chat_id: ChatId,
    title: String,
    is_working: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BotsSectionSnapshot {
    catalog: Arc<BotCatalogSnapshot>,
    active_surface: ActiveSurface,
    active_chat_id: Option<ChatId>,
    bot_chats: Vec<(BotId, Vec<BotChatRowModel>)>,
}

impl BotsSectionSnapshot {
    fn capture(store: &AppState) -> Self {
        let catalog = Arc::clone(store.bot_catalog());

        let bot_chats = catalog
            .bots
            .iter()
            .map(|summary| {
                let rows = store
                    .bot_chats(&summary.bot.id)
                    .into_iter()
                    .take(8)
                    .map(|chat| BotChatRowModel {
                        chat_id: chat.chat_id.clone(),
                        title: chat.title.clone(),
                        is_working: chat.phase.is_working(),
                    })
                    .collect();

                (summary.bot.id.clone(), rows)
            })
            .collect();

        Self {
            catalog,
            active_surface: store.active_surface(),
            active_chat_id: store.active_chat_id().cloned(),
            bot_chats,
        }
    }

    fn matches_live_chat_rows(&self, store: &AppState) -> bool {
        if self.active_surface != store.active_surface()
            || self.active_chat_id.as_ref() != store.active_chat_id()
        {
            return false;
        }

        let chats = store.chats();

        for (_, rows) in &self.bot_chats {
            for row in rows {
                let Some(live) = chats.iter().find(|chat| chat.chat_id == row.chat_id) else {
                    return false;
                };

                if live.title != row.title || live.phase.is_working() != row.is_working {
                    return false;
                }
            }
        }

        true
    }

    fn chats_for(&self, bot_id: &BotId) -> &[BotChatRowModel] {
        self.bot_chats
            .iter()
            .find(|(id, _)| id == bot_id)
            .map(|(_, rows)| rows.as_slice())
            .unwrap_or(&[])
    }

    fn total_needs_you(&self) -> u32 {
        self.catalog.bots.iter().map(|b| b.needs_you_count).sum()
    }
}

pub(super) struct SidebarBotsSection {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    snapshot: BotsSectionSnapshot,
    last_bots_revision: u64,
    last_chats_catalog_revision: u64,
    last_data_revision: u64,
    window_visible: bool,
    header: Entity<CollapsibleSectionHeader>,
    disclosures: AnimatedDisclosureSet,
    context_menu: AnimatedPresence<(BotSummary, SidebarMenuAnchor)>,
    _subscriptions: Vec<Subscription>,
}

impl SidebarBotsSection {
    pub(super) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (
            snapshot,
            last_bots_revision,
            last_chats_catalog_revision,
            last_data_revision,
            window_visible,
        ) = {
            let s = store.read(cx);

            (
                BotsSectionSnapshot::capture(s),
                s.bots_revision(),
                s.chats_catalog_revision(),
                s.data_revision(),
                s.is_window_visible(),
            )
        };

        let header_config =
            CollapsibleSectionHeaderConfig::new("sidebar-bots", tr!(cx, "bot.section_title"))
                .action(IconName::Plus, tr!(cx, "bot.create"))
                .header_selector("sidebar-bots-header")
                .toggle_selector("sidebar-bots-toggle")
                .action_selector("sidebar-create-bot");

        let header = cx.new(|cx| CollapsibleSectionHeader::new(header_config, true, cx));
        let initial_needs_you = snapshot.total_needs_you();

        if initial_needs_you > 0 {
            header.update(cx, |hdr, cx| {
                hdr.set_badge(
                    Some((
                        SharedString::from(initial_needs_you.to_string()),
                        UiTone::Warn,
                    )),
                    cx,
                );
            });
        }

        let header_sub = cx.subscribe(&header, |this, _hdr, event, cx| match event {
            SectionHeaderEvent::Toggle => {
                let now_open = this.disclosures.toggle(
                    BOTS_SECTION_KEY,
                    |this| &mut this.disclosures,
                    |_, _, _| {},
                    cx,
                );

                this.header.update(cx, |hdr, cx| hdr.set_open(now_open, cx));
                cx.notify();
            }
            SectionHeaderEvent::ActionClicked => {
                this.overlays.update(cx, |overlays, cx| {
                    overlays.open_create_bot(cx);
                });
            }
        });

        let store_sub = cx.observe(&store, |this, store, cx| {
            let s = store.read(cx);
            let bots_rev = s.bots_revision();
            let chats_cat_rev = s.chats_catalog_revision();
            let data_rev = s.data_revision();

            if bots_rev == this.last_bots_revision
                && chats_cat_rev == this.last_chats_catalog_revision
                && data_rev == this.last_data_revision
            {
                return;
            }

            let structural_changed = bots_rev != this.last_bots_revision
                || chats_cat_rev != this.last_chats_catalog_revision;
            this.last_bots_revision = bots_rev;
            this.last_chats_catalog_revision = chats_cat_rev;
            this.last_data_revision = data_rev;

            if !structural_changed && this.snapshot.matches_live_chat_rows(s) {
                return;
            }

            let next = BotsSectionSnapshot::capture(s);

            if this.snapshot != next {
                let total_needs_you = next.total_needs_you();

                this.header.update(cx, |hdr, cx| {
                    hdr.set_badge(
                        (total_needs_you > 0).then(|| {
                            (
                                SharedString::from(total_needs_you.to_string()),
                                UiTone::Warn,
                            )
                        }),
                        cx,
                    );
                });

                this.disclosures.retain(|key| {
                    key == &BOTS_SECTION_KEY
                        || key.as_ref().strip_prefix("bot:").is_some_and(|raw_id| {
                            next.catalog
                                .bots
                                .iter()
                                .any(|summary| summary.bot.id.as_str() == raw_id)
                        })
                });

                this.snapshot = next;

                if this.window_visible {
                    cx.notify();
                }
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if this.window_visible {
                cx.notify();
            }
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            let title = tr!(cx, "bot.section_title");
            let tooltip = tr!(cx, "bot.create");

            this.header.update(cx, |hdr, cx| {
                hdr.set_title(title, cx);
                hdr.set_action_tooltip(Some(tooltip), cx);
            });

            if this.window_visible {
                cx.notify();
            }
        });

        let window_runtime = store.read(cx).window_runtime().clone();

        let window_runtime_sub = cx.observe(&window_runtime, |this, rt, cx| {
            let visible = rt.read(cx).window_visible();

            if this.window_visible == visible {
                return;
            }

            this.window_visible = visible;

            if !visible {
                this.header.update(cx, |hdr, cx| hdr.clear_hover(cx));
            } else {
                cx.notify();
            }
        });

        let mut disclosures = AnimatedDisclosureSet::new();
        disclosures.open_immediately(BOTS_SECTION_KEY);

        Self {
            store,
            overlays,
            snapshot,
            last_bots_revision,
            last_chats_catalog_revision,
            last_data_revision,
            window_visible,
            header,
            disclosures,
            context_menu: AnimatedPresence::closed(),
            _subscriptions: vec![
                header_sub,
                store_sub,
                window_runtime_sub,
                theme_sub,
                locale_sub,
            ],
        }
    }

    #[cfg(test)]
    pub(super) fn is_header_hovered(&self, cx: &gpui::App) -> bool {
        self.header.read(cx).is_hovered()
    }

    #[cfg(test)]
    pub(super) fn is_section_collapsed(&self) -> bool {
        !self.disclosures.is_open(&BOTS_SECTION_KEY)
    }

    #[cfg(test)]
    pub(super) fn is_context_menu_open(&self) -> bool {
        self.context_menu.is_open()
    }

    fn open_menu_bot_id(&self) -> Option<&BotId> {
        let ((summary, _), is_open) = self.context_menu.current()?;
        is_open.then_some(&summary.bot.id)
    }

    fn open_or_create_bot_chat(
        &self,
        summary: &BotSummary,
        force_new: bool,
        open_panel: bool,
        cx: &mut Context<Self>,
    ) {
        AppActions::new(&self.store, &self.overlays)
            .open_or_create_bot_chat(summary, force_new, open_panel, cx);
    }

    fn toggle_bot_paused(&self, bot_id: BotId, paused: bool, cx: &mut Context<Self>) {
        AppActions::new(&self.store, &self.overlays).toggle_bot_paused(bot_id, paused, cx);
    }

    fn render_context_menu(&self, cx: &Context<Self>) -> Option<ContextMenu> {
        let ((summary, anchor), is_open) = self.context_menu.current()?;
        let bot = &summary.bot;
        let bot_id = bot.id.clone();
        let bot_name = bot.name.clone();
        let is_paused = bot.paused;

        let this_new = cx.entity().clone();
        let summary_new = summary.clone();
        let this_panel = cx.entity().clone();
        let summary_panel = summary.clone();
        let this_pause = cx.entity().clone();
        let bot_id_pause = bot_id.clone();
        let overlays_edit = self.overlays.clone();
        let bot_id_edit = bot_id.clone();
        let store_reveal = self.store.clone();
        let bot_id_reveal = bot_id.clone();
        let store_delete = self.store.clone();
        let overlays_delete = self.overlays.clone();
        let bot_id_delete = bot_id.clone();
        let this_dismiss = cx.entity().clone();

        let pause_label = if is_paused {
            tr!(cx, "bot.resume")
        } else {
            tr!(cx, "bot.pause")
        };

        let items = vec![
            ContextMenuItem::action(tr!(cx, "bot.new_chat"), move |_window, cx| {
                this_new.update(cx, |this, cx| {
                    this.open_or_create_bot_chat(&summary_new, true, true, cx);
                });
            })
            .with_icon(IconName::Plus)
            .with_debug_selector("sidebar-bot-menu-new-chat"),
            ContextMenuItem::action(tr!(cx, "bot.open_panel"), move |_window, cx| {
                this_panel.update(cx, |this, cx| {
                    this.open_or_create_bot_chat(&summary_panel, false, true, cx);
                });
            })
            .with_icon(IconName::PanelRight)
            .with_debug_selector("sidebar-bot-menu-open-panel"),
            ContextMenuItem::Separator,
            ContextMenuItem::action(pause_label, move |_window, cx| {
                this_pause.update(cx, |this, cx| {
                    this.toggle_bot_paused(bot_id_pause.clone(), !is_paused, cx);
                });
            })
            .with_icon(if is_paused {
                IconName::Play
            } else {
                IconName::Square
            })
            .with_debug_selector("sidebar-bot-menu-toggle-pause"),
            ContextMenuItem::action(tr!(cx, "bot.edit"), move |_window, cx| {
                overlays_edit.update(cx, |overlays, cx| {
                    overlays.open_edit_bot(bot_id_edit.clone(), cx);
                });
            })
            .with_icon(IconName::Pencil)
            .with_debug_selector("sidebar-bot-menu-edit"),
            ContextMenuItem::action(tr!(cx, "bot.reveal_home"), move |_window, cx| {
                open_bot_home_dir(&store_reveal, &bot_id_reveal, cx);
            })
            .with_icon(IconName::FolderOpen)
            .with_debug_selector("sidebar-bot-menu-reveal-home"),
            ContextMenuItem::Separator,
            ContextMenuItem::action(tr!(cx, "bot.delete"), move |_window, cx| {
                AppActions::new(&store_delete, &overlays_delete).request_lifecycle(
                    LifecycleRequest::DeleteBot {
                        bot_id: bot_id_delete.clone(),
                        name: bot_name.clone(),
                    },
                    None,
                    cx,
                );
            })
            .with_icon(IconName::Trash)
            .with_debug_selector("sidebar-bot-menu-delete")
            .danger(),
        ];

        let id = SharedString::from(format!("sidebar-bot-menu-{}", bot.id.as_str()));

        let menu = match *anchor {
            SidebarMenuAnchor::Cursor(position) => ContextMenu::new(id, position, items),
            SidebarMenuAnchor::Button(bounds) => ContextMenu::attached(
                id,
                bounds,
                Anchor::BottomRight,
                Anchor::TopRight,
                point(px(0.0), px(4.0)),
                items,
            ),
        };

        Some(
            menu.open(is_open)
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

    fn render_bot_row(&self, summary: &BotSummary, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let bot = &summary.bot;
        let bot_id = bot.id.clone();
        let bot_dom_id = bot.id.as_str().to_string();
        let bot_group = SharedString::from(format!("sidebar-bot-row-{bot_dom_id}"));
        let chats = self.snapshot.chats_for(&bot.id);
        let disclosure_key = bot_disclosure_key(&bot.id);
        let is_expanded = self.disclosures.is_open(&disclosure_key);
        let is_mounted = self.disclosures.is_mounted(&disclosure_key);
        let initial_open = self.disclosures.initial_open(&disclosure_key);
        let is_menu_open = self.open_menu_bot_id() == Some(&bot.id);

        let is_bot_active = self.snapshot.active_surface == ActiveSurface::Workspace
            && self
                .snapshot
                .active_chat_id
                .as_ref()
                .is_some_and(|active_id| {
                    bot.home_chat_id.as_ref() == Some(active_id)
                        || chats.iter().any(|row| &row.chat_id == active_id)
                });

        let hover_surface = theme.sidebar_hover;
        let selected_surface = theme.sidebar_selected;

        let (row_bg, row_border, action_surface) = if is_bot_active {
            (
                selected_surface,
                theme.sidebar_selected_border,
                selected_surface,
            )
        } else if is_menu_open {
            (hover_surface, Hsla::transparent_black(), hover_surface)
        } else {
            (
                Hsla::transparent_black(),
                Hsla::transparent_black(),
                hover_surface,
            )
        };

        let summary_click = summary.clone();
        let summary_right = summary.clone();
        let summary_more = summary.clone();
        let summary_new_chat = summary.clone();
        let disclosure_key_toggle = disclosure_key.clone();
        let this_more = cx.entity().clone();
        let this_new = cx.entity().clone();

        let avatar_el = render_bot_avatar(bot.avatar_emoji.as_deref(), is_bot_active, false, theme);

        let tooltip_label = summary
            .specialty_preview
            .as_deref()
            .map(|spec| SharedString::from(format!("{} - {spec}", bot.name)))
            .unwrap_or_else(|| SharedString::from(bot.name.clone()));

        let bot_more_btn = MenuTrigger::new(sidebar_action_icon_button(
            SharedString::from(format!("bot-more-{bot_dom_id}")),
            format!("bot-more:{bot_dom_id}"),
            SharedString::from(format!("bot-more-btn-{bot_dom_id}")),
            IconName::EllipsisVertical,
            px(13.0),
            theme,
        ))
        .open(is_menu_open)
        .on_open(move |bounds, _window, cx| {
            let summary = summary_more.clone();

            this_more.update(cx, |this, cx| {
                this.context_menu
                    .open((summary, SidebarMenuAnchor::Button(bounds)), cx);
            });
        });

        let bot_add_btn = sidebar_action_icon_button(
            SharedString::from(format!("bot-add-chat-{bot_dom_id}")),
            format!("bot-add-chat:{bot_dom_id}"),
            SharedString::from(format!("bot-add-btn-{bot_dom_id}")),
            IconName::Plus,
            px(14.0),
            theme,
        )
        .tooltip(tooltip_text(tr!(cx, "bot.new_chat")))
        .on_click(move |_ev, _window, cx| {
            cx.stop_propagation();

            let summary = summary_new_chat.clone();

            this_new.update(cx, |this, cx| {
                this.open_or_create_bot_chat(&summary, true, true, cx);
            });
        });

        let expand_slot = if !chats.is_empty() {
            let action_hover_bg = theme.sidebar_action_hover;

            center_box()
                .id(SharedString::from(format!(
                    "sidebar-bot-expand-{bot_dom_id}"
                )))
                .debug_selector({
                    let id = bot_dom_id.clone();
                    move || format!("sidebar-bot-expand:{id}")
                })
                .size(px(16.0))
                .rounded(px(4.0))
                .flex_shrink_0()
                .hover(move |s| s.bg(action_hover_bg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    cx.stop_propagation();

                    this.disclosures.toggle(
                        disclosure_key_toggle.clone(),
                        |this| &mut this.disclosures,
                        |_, _, _| {},
                        cx,
                    );

                    cx.notify();
                }))
                .child(render_rotating_chevron(
                    SharedString::from(format!("sidebar-bot-chevron-{bot_dom_id}")),
                    is_expanded,
                    px(11.0),
                    theme.fg_muted,
                ))
                .into_any_element()
        } else {
            // Reserve the exact 16px disclosure slot so bots with and without chats stay aligned.
            center_box()
                .size(px(16.0))
                .flex_shrink_0()
                .into_any_element()
        };

        let title_fg = if is_bot_active || is_menu_open {
            theme.fg_primary
        } else if bot.paused {
            theme.fg_muted
        } else {
            theme.fg_secondary
        };

        let hover_title_fg = theme.fg_primary;

        let mut trailing_status = h_stack(4.0)
            .flex_shrink_0()
            .opacity(if is_menu_open { 0.0 } else { 1.0 })
            .group_hover(bot_group.clone(), |s| s.opacity(0.0));

        let mut has_trailing_status = false;

        if summary.active_run_count > 0 {
            has_trailing_status = true;

            trailing_status = trailing_status.child(
                DotPulseSpinner::new(SharedString::from(format!("sidebar-bot-run-{bot_dom_id}")))
                    .size(px(12.0))
                    .color(theme.accent)
                    .active(self.window_visible),
            );
        }

        if summary.needs_you_count > 0 {
            has_trailing_status = true;
            trailing_status = trailing_status.child(
                Badge::new(summary.needs_you_count.to_string())
                    .tone(UiTone::Warn)
                    .compact(),
            );
        } else if bot.paused {
            has_trailing_status = true;
            trailing_status = trailing_status.child(
                Badge::new(tr!(cx, "bot.paused_badge"))
                    .tone(UiTone::Neutral)
                    .compact(),
            );
        }

        let mut row = div()
            .id(bot_group.clone())
            .debug_selector({
                let id = bot_dom_id.clone();
                move || format!("sidebar-bot-row:{id}")
            })
            .group(bot_group.clone())
            .relative()
            .flex()
            .items_center()
            .gap(px(6.0))
            .w_full()
            .h(px(32.0))
            .pl(px(6.0))
            .pr(px(8.0))
            .surface(8.0, row_border, row_bg)
            .cursor_pointer()
            .when(!is_bot_active, |el| el.hover(move |s| s.bg(hover_surface)))
            .tooltip(tooltip_text(tooltip_label))
            .on_mouse_down(MouseButton::Left, |_, window, _| {
                window.prevent_default();
            })
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.open_or_create_bot_chat(&summary_click, false, true, cx);
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();

                    this.context_menu.open(
                        (
                            summary_right.clone(),
                            SidebarMenuAnchor::Cursor(event.position + point(px(2.0), px(2.0))),
                        ),
                        cx,
                    );
                }),
            )
            .child(expand_slot)
            .child(avatar_el)
            .child(
                div()
                    .debug_selector({
                        let id = bot_dom_id.clone();
                        move || format!("sidebar-bot-name:{id}")
                    })
                    .ellipsis()
                    .text_size(px(13.0))
                    .line_height(px(18.0))
                    .font_weight(FontWeight::NORMAL)
                    .text_color(title_fg)
                    .group_hover(bot_group.clone(), move |s| s.text_color(hover_title_fg))
                    .child(SharedString::from(bot.name.clone())),
            );

        if has_trailing_status {
            row = row.child(trailing_status);
        }

        row = row.child(
            sidebar_hover_actions_strip(
                format!("bot-actions:{bot_dom_id}"),
                action_surface,
                16.0,
                8.0,
                is_menu_open,
                bot_group,
            )
            .id(SharedString::from(format!("bot-actions-{bot_dom_id}")))
            .gap(px(2.0))
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(bot_more_btn)
            .child(bot_add_btn),
        );

        let mut block = v_flex().w_full().child(row);

        if is_mounted && !chats.is_empty() {
            let mut chat_list = v_stack(1.0)
                .relative()
                .pt(px(1.0))
                .pl(px(WORKSPACE_TAB_BODY_INDENT))
                .w_full();

            for chat_row in chats {
                let chat_id = chat_row.chat_id.clone();
                let chat_dom = chat_row.chat_id.as_str().to_string();
                let is_selected = self.snapshot.active_surface == ActiveSurface::Workspace
                    && self.snapshot.active_chat_id.as_ref() == Some(&chat_row.chat_id);
                let store_select = self.store.clone();
                let title = display_chat_title(&chat_row.title, cx);

                let (chat_bg, chat_border) = if is_selected {
                    (selected_surface, theme.sidebar_selected_border)
                } else {
                    (Hsla::transparent_black(), Hsla::transparent_black())
                };

                chat_list = chat_list.child(
                    h_stack(6.0)
                        .id(SharedString::from(format!("sidebar-bot-chat-{chat_dom}")))
                        .debug_selector({
                            let id = chat_dom.clone();
                            move || format!("sidebar-bot-chat:{id}")
                        })
                        .w_full()
                        .h(px(32.0))
                        .pl(px(9.0))
                        .pr(px(8.0))
                        .surface(8.0, chat_border, chat_bg)
                        .cursor_pointer()
                        .when(!is_selected, |el| el.hover(move |s| s.bg(hover_surface)))
                        .on_click(move |_event, _window, cx| {
                            store_select.update(cx, |store, cx| {
                                store.select_chat(&chat_id, cx);
                            });
                        })
                        .when(chat_row.is_working, |el| {
                            el.child(
                                DotPulseSpinner::new(SharedString::from(format!(
                                    "sidebar-bot-chat-spin-{chat_dom}"
                                )))
                                .size(px(10.0))
                                .color(theme.accent)
                                .active(self.window_visible),
                            )
                        })
                        .child(
                            text_el(
                                13.0,
                                if is_selected {
                                    theme.fg_primary
                                } else {
                                    theme.fg_secondary
                                },
                                title,
                            )
                            .line_height(px(18.0))
                            .ellipsis(),
                        ),
                );
            }

            if !is_expanded {
                chat_list = chat_list.child(div().absolute().inset_0().occlude());
            }

            block = block.child(
                div()
                    .w_full()
                    .debug_selector({
                        let id = bot_id.as_str().to_string();
                        move || format!("sidebar-bot-chats-reveal:{id}")
                    })
                    .child(
                        CollapsibleReveal::new(
                            SharedString::from(format!("sidebar-bot-chats-reveal-{bot_dom_id}")),
                            is_expanded,
                            chat_list,
                        )
                        .initial_open(initial_open),
                    ),
            );
        }

        block
    }
}

impl Render for SidebarBotsSection {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bots = self.snapshot.catalog.bots.as_slice();
        let section_open = self.disclosures.is_open(&BOTS_SECTION_KEY);
        let section_mounted = self.disclosures.is_mounted(&BOTS_SECTION_KEY);
        let section_initial_open = self.disclosures.initial_open(&BOTS_SECTION_KEY);

        let mut root = v_flex().w_full().child(self.header.clone());

        if section_mounted {
            let mut list = v_stack(2.0).relative().pb(px(4.0)).w_full();

            if bots.is_empty() {
                let overlays_empty = self.overlays.clone();
                let hover_surface = theme.sidebar_hover;

                list = list.child(
                    h_stack(6.0)
                        .id("sidebar-bots-empty-create")
                        .debug_selector(|| "sidebar-bots-empty-create".to_string())
                        .h(px(32.0))
                        .px(px(8.0))
                        .rounded(px(8.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_surface))
                        .on_click(move |_event, _window, cx| {
                            overlays_empty.update(cx, |overlays, cx| {
                                overlays.open_create_bot(cx);
                            });
                        })
                        .child(
                            Icon::new(IconName::Bot)
                                .size(px(14.0))
                                .color(theme.fg_muted),
                        )
                        .child(text_el(12.5, theme.fg_muted, tr!(cx, "bot.empty"))),
                );
            } else {
                for summary in bots {
                    list = list.child(self.render_bot_row(summary, cx));
                }
            }

            if !section_open {
                list = list.child(div().absolute().inset_0().occlude());
            }

            root = root.child(
                div()
                    .w_full()
                    .debug_selector(|| "sidebar-bots-reveal".to_string())
                    .child(
                        CollapsibleReveal::new("sidebar-bots-reveal", section_open, list)
                            .initial_open(section_initial_open),
                    ),
            );
        }

        if let Some(menu) = self.render_context_menu(cx) {
            root = root.child(menu);
        }

        root
    }
}
