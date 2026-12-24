//! Isolated sidebar `Bots` section observing only `bots_revision`, active chat selection,
//! and Bot chat list summaries so Bot catalog updates never redraw the standard Workspaces tree.

use std::collections::HashSet;
use std::sync::Arc;

use gpui::prelude::FluentBuilder;
use gpui::{
    Anchor, Context, Div, Entity, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window,
    div, point, px,
};
use nmd_base::id::{BotId, ChatId};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::bot::{BotCatalogSnapshot, BotRecordPatch, BotSummary};
use nmd_ui::{
    ActiveTheme, Badge, CollapsibleReveal, ContextMenuItem, DotPulseSpinner, Icon, IconButton,
    IconName, PopoverMenu, Theme, ToastTone, UiSize, UiTone, render_rotating_chevron, tooltip_text,
};

use super::super::ShellOverlayState;
use super::super::settings_helpers::OverlayToastExt;
use crate::app_state::{ActiveSurface, AppState, display_chat_title};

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
}

pub(super) struct SidebarBotsSection {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    snapshot: BotsSectionSnapshot,
    last_bots_revision: u64,
    last_chats_catalog_revision: u64,
    last_data_revision: u64,
    window_visible: bool,
    section_open: bool,
    expanded_bots: HashSet<BotId>,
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
            if this.window_visible {
                cx.notify();
            }
        });

        Self {
            store,
            overlays,
            snapshot,
            last_bots_revision,
            last_chats_catalog_revision,
            last_data_revision,
            window_visible,
            section_open: true,
            expanded_bots: HashSet::new(),
            _subscriptions: vec![store_sub, theme_sub, locale_sub],
        }
    }

    pub(super) fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.window_visible == visible {
            return;
        }

        self.window_visible = visible;

        if visible {
            cx.notify();
        }
    }

    fn open_or_create_bot_chat(
        &self,
        summary: &BotSummary,
        force_new: bool,
        open_panel: bool,
        cx: &mut Context<Self>,
    ) {
        let bot = summary.bot.clone();

        if !force_new {
            let existing_chat_id = {
                let s = self.store.read(cx);

                bot.home_chat_id
                    .as_ref()
                    .filter(|id| s.has_open_chat(id))
                    .cloned()
                    .or_else(|| {
                        s.bot_chats(&bot.id)
                            .first()
                            .map(|chat| chat.chat_id.clone())
                    })
            };

            if let Some(chat_id) = existing_chat_id {
                self.store.update(cx, |store, cx| {
                    store.select_chat(&chat_id, cx);

                    if open_panel {
                        store.open_bot_panel_tab(&chat_id, bot.id.clone(), cx);
                    }
                });

                return;
            }
        }

        let (runtime, provider) = {
            let s = self.store.read(cx);

            let provider = s
                .provider_by_id(&bot.provider_id)
                .or_else(|| s.default_provider())
                .cloned();

            (s.runtime().clone(), provider)
        };

        let Some(provider) = provider else {
            let msg = tr!(cx, "bot.provider_required");

            self.overlays.toast_err(msg, None, cx);

            return;
        };

        let set_home = bot.home_chat_id.is_none();

        let title = if force_new {
            None
        } else {
            Some(bot.name.clone())
        };

        let create_fut = runtime.create_bot_chat(bot, provider, title, set_home, cx);
        let store = self.store.downgrade();
        let overlays = self.overlays.downgrade();

        cx.spawn(async move |_this, cx| match create_fut.await {
            Ok(record) => {
                let _ = store.update(cx, |store, cx| {
                    store.upsert_bot_chat_summary(record, true, open_panel, cx);
                });
            }
            Err(err) => {
                let _ = overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        tr!(cx, "bot.save_failed"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    fn toggle_bot_paused(&self, bot_id: BotId, paused: bool, cx: &mut Context<Self>) {
        let runtime = self.store.read(cx).runtime().clone();

        let patch = BotRecordPatch {
            paused: Some(paused),
            ..BotRecordPatch::default()
        };

        let fut = runtime.update_bot(bot_id, patch, cx);
        let overlays = self.overlays.downgrade();

        cx.spawn(async move |_this, cx| {
            if let Err(err) = fut.await {
                let _ = overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        tr!(cx, "bot.save_failed"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    fn render_bot_row(&self, summary: &BotSummary, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let bot = &summary.bot;
        let bot_id = bot.id.clone();
        let bot_dom_id = bot.id.as_str().to_string();
        let chats = self.snapshot.chats_for(&bot.id);
        let is_expanded = self.expanded_bots.contains(&bot.id);

        let is_bot_active = self.snapshot.active_surface == ActiveSurface::Workspace
            && self
                .snapshot
                .active_chat_id
                .as_ref()
                .is_some_and(|active_id| {
                    bot.home_chat_id.as_ref() == Some(active_id)
                        || chats.iter().any(|row| &row.chat_id == active_id)
                });

        let hover_bg = theme.bg_control;
        let active_bg = theme.accent_soft;

        let summary_click = summary.clone();
        let summary_new_chat = summary.clone();
        let summary_panel = summary.clone();
        let bot_id_expand = bot_id.clone();
        let bot_id_pause = bot_id.clone();
        let bot_id_edit = bot_id.clone();
        let bot_id_delete = bot_id.clone();
        let bot_id_reveal = bot_id.clone();
        let bot_name_delete = bot.name.clone();
        let is_paused = bot.paused;

        let overlays_edit = self.overlays.clone();
        let overlays_delete = self.overlays.clone();
        let store_reveal = self.store.clone();
        let this_new = cx.entity().clone();
        let this_panel = cx.entity().clone();
        let this_pause = cx.entity().clone();

        let avatar_el = if let Some(emoji) = bot
            .avatar_emoji
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(18.0))
                .text_size(px(13.0))
                .flex_shrink_0()
                .child(SharedString::from(emoji.to_string()))
                .into_any_element()
        } else {
            Icon::new(IconName::Bot)
                .size(px(14.0))
                .color(if is_bot_active {
                    theme.accent
                } else {
                    theme.fg_muted
                })
                .into_any_element()
        };

        let tooltip_label = summary
            .specialty_preview
            .as_deref()
            .map(|spec| SharedString::from(format!("{} - {spec}", bot.name)))
            .unwrap_or_else(|| SharedString::from(bot.name.clone()));

        let menu = PopoverMenu::new(format!("bot-row-menu-{bot_dom_id}"))
            .attach(Anchor::BottomRight)
            .anchor(Anchor::TopRight)
            .offset(point(px(0.0), px(4.0)))
            .trigger(
                IconButton::new(
                    SharedString::from(format!("bot-row-more-{bot_dom_id}")),
                    IconName::EllipsisVertical,
                )
                .size(UiSize::Xs)
                .ghost(),
            )
            .items(move |_window, cx| {
                let mut items = Vec::new();

                let this_new_inner = this_new.clone();
                let summary_new_inner = summary_new_chat.clone();

                items.push(
                    ContextMenuItem::action(tr!(cx, "bot.new_chat"), move |_window, cx| {
                        this_new_inner.update(cx, |this, cx| {
                            this.open_or_create_bot_chat(&summary_new_inner, true, true, cx);
                        });
                    })
                    .with_icon(IconName::Plus),
                );

                let this_panel_inner = this_panel.clone();
                let summary_panel_inner = summary_panel.clone();

                items.push(
                    ContextMenuItem::action(tr!(cx, "bot.open_panel"), move |_window, cx| {
                        this_panel_inner.update(cx, |this, cx| {
                            this.open_or_create_bot_chat(&summary_panel_inner, false, true, cx);
                        });
                    })
                    .with_icon(IconName::PanelRight),
                );

                items.push(ContextMenuItem::Separator);

                let this_pause_inner = this_pause.clone();
                let bot_id_pause_inner = bot_id_pause.clone();

                let pause_label = if is_paused {
                    tr!(cx, "bot.resume")
                } else {
                    tr!(cx, "bot.pause")
                };

                items.push(
                    ContextMenuItem::action(pause_label, move |_window, cx| {
                        this_pause_inner.update(cx, |this, cx| {
                            this.toggle_bot_paused(bot_id_pause_inner.clone(), !is_paused, cx);
                        });
                    })
                    .with_icon(if is_paused {
                        IconName::Play
                    } else {
                        IconName::Square
                    }),
                );

                let overlays_edit_inner = overlays_edit.clone();
                let bot_id_edit_inner = bot_id_edit.clone();

                items.push(
                    ContextMenuItem::action(tr!(cx, "bot.edit"), move |_window, cx| {
                        overlays_edit_inner.update(cx, |overlays, cx| {
                            overlays.open_edit_bot(bot_id_edit_inner.clone(), cx);
                        });
                    })
                    .with_icon(IconName::Pencil),
                );

                let store_reveal_inner = store_reveal.clone();
                let bot_id_reveal_inner = bot_id_reveal.clone();

                items.push(
                    ContextMenuItem::action(tr!(cx, "bot.reveal_home"), move |_window, cx| {
                        if let Some(dir) = store_reveal_inner
                            .read(cx)
                            .bot_home_dir(&bot_id_reveal_inner)
                        {
                            cx.open_with_system(&dir);
                        }
                    })
                    .with_icon(IconName::FolderOpen),
                );

                items.push(ContextMenuItem::Separator);

                let overlays_delete_inner = overlays_delete.clone();
                let bot_id_delete_inner = bot_id_delete.clone();
                let bot_name_delete_inner = bot_name_delete.clone();

                items.push(
                    ContextMenuItem::action(tr!(cx, "bot.delete"), move |_window, cx| {
                        overlays_delete_inner.update(cx, |overlays, cx| {
                            overlays.confirm_delete_bot(
                                bot_id_delete_inner.clone(),
                                bot_name_delete_inner.clone(),
                                cx,
                            );
                        });
                    })
                    .with_icon(IconName::Trash)
                    .danger(),
                );

                items
            });

        let mut row = div()
            .id(SharedString::from(format!("sidebar-bot-row-{bot_dom_id}")))
            .debug_selector({
                let id = bot_dom_id.clone();

                move || format!("sidebar-bot-row-{id}")
            })
            .flex()
            .items_center()
            .gap(px(5.0))
            .w_full()
            .h(px(28.0))
            .px(px(6.0))
            .rounded(px(7.0))
            .cursor_pointer()
            .when(is_bot_active, |el| el.bg(active_bg))
            .hover(move |s| s.bg(if is_bot_active { active_bg } else { hover_bg }))
            .tooltip(tooltip_text(tooltip_label))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.open_or_create_bot_chat(&summary_click, false, true, cx);
            }));

        if !chats.is_empty() {
            row = row.child(
                div()
                    .id(SharedString::from(format!(
                        "sidebar-bot-expand-{bot_dom_id}"
                    )))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(16.0))
                    .rounded(px(4.0))
                    .flex_shrink_0()
                    .hover(move |s| s.bg(hover_bg))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        cx.stop_propagation();

                        if !this.expanded_bots.remove(&bot_id_expand) {
                            this.expanded_bots.insert(bot_id_expand.clone());
                        }

                        cx.notify();
                    }))
                    .child(render_rotating_chevron(
                        SharedString::from(format!("sidebar-bot-chevron-{bot_dom_id}")),
                        is_expanded,
                        px(11.0),
                        theme.fg_muted,
                    )),
            );
        }

        row = row.child(avatar_el).child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(12.5))
                .font_weight(if is_bot_active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if bot.paused {
                    theme.fg_muted
                } else {
                    theme.fg_primary
                })
                .truncate()
                .child(SharedString::from(bot.name.clone())),
        );

        if summary.active_run_count > 0 {
            row = row.child(
                DotPulseSpinner::new(SharedString::from(format!("sidebar-bot-run-{bot_dom_id}")))
                    .size(px(4.5))
                    .color(theme.accent),
            );
        }

        if summary.needs_you_count > 0 {
            row = row.child(Badge::new(summary.needs_you_count.to_string()).tone(UiTone::Warn));
        } else if bot.paused {
            row = row.child(Badge::new(tr!(cx, "bot.paused_badge")).tone(UiTone::Neutral));
        }

        row = row.child(
            div()
                .flex_shrink_0()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(menu),
        );

        let mut block = div().flex().flex_col().w_full().child(row);

        if is_expanded && !chats.is_empty() {
            let mut chat_list = div()
                .flex()
                .flex_col()
                .gap(px(1.0))
                .pl(px(22.0))
                .pr(px(4.0))
                .py(px(2.0));

            for chat_row in chats {
                let chat_id = chat_row.chat_id.clone();
                let chat_dom = chat_row.chat_id.as_str().to_string();

                let is_selected = self.snapshot.active_surface == ActiveSurface::Workspace
                    && self.snapshot.active_chat_id.as_ref() == Some(&chat_row.chat_id);

                let store_select = self.store.clone();
                let title = display_chat_title(&chat_row.title, cx);

                chat_list = chat_list.child(
                    div()
                        .id(SharedString::from(format!("sidebar-bot-chat-{chat_dom}")))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .h(px(24.0))
                        .px(px(8.0))
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .when(is_selected, |el| el.bg(active_bg))
                        .hover(move |s| s.bg(if is_selected { active_bg } else { hover_bg }))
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
                                .size(px(4.0))
                                .color(theme.accent),
                            )
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.0))
                                .text_color(if is_selected {
                                    theme.fg_primary
                                } else {
                                    theme.fg_secondary
                                })
                                .truncate()
                                .child(title),
                        ),
                );
            }

            block = block.child(chat_list);
        }

        block
    }
}

impl Render for SidebarBotsSection {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let catalog = Arc::clone(&self.snapshot.catalog);
        let bots = catalog.bots.as_slice();
        let total_needs_you: u32 = bots.iter().map(|b| b.needs_you_count).sum();
        let overlays_add = self.overlays.clone();
        let section_fg = theme.fg_primary.opacity(0.50);
        let section_hover_fg = theme.fg_secondary;

        let header = div()
            .id("sidebar-bots-header")
            .debug_selector(|| "sidebar-bots-header".to_string())
            .flex()
            .items_center()
            .justify_between()
            .w_full()
            .h(px(26.0))
            .pl(px(4.0))
            .pr(px(2.0))
            .child(
                div()
                    .id("sidebar-bots-toggle")
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .cursor_pointer()
                    .hover(move |s| s.text_color(section_hover_fg))
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.section_open = !this.section_open;

                        cx.notify();
                    }))
                    .child(render_rotating_chevron(
                        "sidebar-bots-chevron",
                        self.section_open,
                        px(12.0),
                        section_fg,
                    ))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(section_fg)
                            .child(tr!(cx, "bot.section_title")),
                    )
                    .when(total_needs_you > 0, |el| {
                        el.child(Badge::new(total_needs_you.to_string()).tone(UiTone::Warn))
                    }),
            )
            .child(
                IconButton::new("sidebar-create-bot", IconName::Plus)
                    .size(UiSize::Xs)
                    .ghost()
                    .tooltip(tooltip_text(tr!(cx, "bot.create")))
                    .on_click(move |_event, _window, cx| {
                        overlays_add.update(cx, |overlays, cx| {
                            overlays.open_create_bot(cx);
                        });
                    }),
            );

        let mut list = div().flex().flex_col().gap(px(2.0)).w_full().pb(px(4.0));

        if bots.is_empty() {
            let overlays_empty = self.overlays.clone();
            let hover_bg = theme.bg_control;

            list = list.child(
                div()
                    .id("sidebar-bots-empty-create")
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .h(px(26.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(move |_event, _window, cx| {
                        overlays_empty.update(cx, |overlays, cx| {
                            overlays.open_create_bot(cx);
                        });
                    })
                    .child(
                        Icon::new(IconName::Bot)
                            .size(px(13.0))
                            .color(theme.fg_muted),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "bot.empty")),
                    ),
            );
        } else {
            for summary in bots {
                list = list.child(self.render_bot_row(summary, cx));
            }
        }

        div()
            .flex()
            .flex_col()
            .w_full()
            .px(px(8.0))
            .child(header)
            .child(
                CollapsibleReveal::new("sidebar-bots-reveal", self.section_open, list)
                    .initial_open(true),
            )
    }
}
