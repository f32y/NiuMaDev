//! Welcome empty view, hibernated chat card, and external session sync lifecycle.

use std::time::Instant;

use gpui::{
    Anchor, App, Context, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, point, px,
};
use nmd_base::id::ChatId;
use nmd_i18n::tr;
use nmd_storage::records::WorkspaceConfig;
use nmd_terminal_ui::terminal_profile_icon;
use nmd_ui::{
    ActiveTheme, Badge, Button, Card, ContextMenuItem, Icon, IconName, PopoverMenu,
    StatusPlaceholderCard, UiSize, UiTone,
};

use super::super::settings_helpers::OverlayToastExt;
use super::{EXTERNAL_SYNC_FOCUS_THROTTLE, WorkspaceView};
use crate::app_state::{ChatSummary, display_chat_title};

impl WorkspaceView {
    pub(super) fn render_welcome(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let store_ref = self.store.read(cx);
        let workspaces = store_ref.workspaces().to_vec();
        let active_ws = self.last_slice.active_workspace.clone();
        let merged_profiles = store_ref.merged_terminal_profiles();

        let default_profile_id = store_ref
            .effective_default_terminal_profile()
            .map(|profile| profile.id);

        let overlays_add = self.overlays.clone();
        let store_start_chat = self.store.clone();
        let overlays_start_chat = self.overlays.clone();
        let store_start_term = self.store.clone();
        let overlays_start_term = self.overlays.clone();
        let store_term_menu = self.store.clone();
        let overlays_term_menu = self.overlays.clone();
        let active_ws_id = active_ws.as_ref().map(|ws| ws.id.clone());

        let mut actions = div().flex().items_center().gap(px(10.0)).pt(px(4.0));

        if let Some(ws_id) = active_ws_id {
            let ws_id_chat = ws_id.clone();
            let ws_id_term = ws_id.clone();
            let ws_id_menu = ws_id;

            let split_bg = theme.bg_control;
            let split_hover_bg = theme.bg_control_hover;
            let split_fg = theme.fg_secondary;
            let split_hover_fg = theme.fg_primary;
            let split_divider = theme.border_subtle;
            let split_height = UiSize::Md.height();
            let split_text_size = UiSize::Md.text_size();
            let split_icon_size = UiSize::Md.icon_size();

            let visible_profiles: Vec<_> = merged_profiles
                .into_iter()
                .filter(|profile| !profile.hidden)
                .collect();

            let term_main_btn = div()
                .id("welcome-start-terminal")
                .debug_selector(|| "welcome-start-terminal".to_string())
                .flex()
                .items_center()
                .gap(px(6.0))
                .h_full()
                .pl(px(14.0))
                .pr(px(11.0))
                .rounded_l_full()
                .cursor_pointer()
                .text_size(split_text_size)
                .font_weight(FontWeight::MEDIUM)
                .text_color(split_fg)
                .hover(move |style| style.bg(split_hover_bg).text_color(split_hover_fg))
                .child(
                    Icon::new(IconName::Terminal)
                        .size(split_icon_size)
                        .color(split_fg),
                )
                .child(tr!(cx, "terminal.new"))
                .on_click(move |_event, _window, cx| {
                    let result = store_start_term.update(cx, |store, cx| {
                        store.create_terminal_tab(Some(ws_id_term.clone()), None, None, cx)
                    });

                    if let Err(err) = result {
                        let msg = tr!(cx, "terminal.new");

                        overlays_start_term.toast_err(msg, Some(err.to_string().into()), cx);
                    }
                });

            let term_profiles_menu = PopoverMenu::new("welcome-terminal-profiles-menu")
                .attach(Anchor::BottomRight)
                .anchor(Anchor::TopRight)
                .offset(point(px(0.0), px(4.0)))
                .min_width(px(220.0))
                .trigger_with_open(move |is_open, _window, cx| {
                    let trigger_theme = cx.theme();

                    let active_bg = if is_open {
                        trigger_theme.bg_control_hover
                    } else {
                        Hsla::transparent_black()
                    };

                    let icon_color = if is_open {
                        trigger_theme.fg_primary
                    } else {
                        trigger_theme.fg_secondary
                    };

                    div()
                        .id("welcome-terminal-profiles-trigger")
                        .debug_selector(|| "welcome-terminal-profiles-trigger".to_string())
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(split_height)
                        .pl(px(8.0))
                        .pr(px(10.0))
                        .rounded_r_full()
                        .bg(active_bg)
                        .cursor_pointer()
                        .hover(move |style| style.bg(split_hover_bg))
                        .child(
                            Icon::new(IconName::ChevronDown)
                                .size(px(14.0))
                                .color(icon_color),
                        )
                })
                .items(move |_window, cx| {
                    let mut items = Vec::new();

                    if visible_profiles.is_empty() {
                        let store_item = store_term_menu.clone();
                        let overlays_item = overlays_term_menu.clone();
                        let ws_item = ws_id_menu.clone();

                        items.push(
                            ContextMenuItem::action(
                                tr!(cx, "terminal.default_title"),
                                move |_window, cx| {
                                    let result = store_item.update(cx, |store, cx| {
                                        store.create_terminal_tab(
                                            Some(ws_item.clone()),
                                            None,
                                            None,
                                            cx,
                                        )
                                    });

                                    if let Err(err) = result {
                                        let msg = tr!(cx, "terminal.new");

                                        overlays_item.toast_err(
                                            msg,
                                            Some(err.to_string().into()),
                                            cx,
                                        );
                                    }
                                },
                            )
                            .with_icon(IconName::Terminal)
                            .with_debug_selector("welcome-terminal-profile:default"),
                        );
                    } else {
                        for profile in &visible_profiles {
                            let store_item = store_term_menu.clone();
                            let overlays_item = overlays_term_menu.clone();
                            let ws_item = ws_id_menu.clone();
                            let profile_id = profile.id.clone();
                            let icon = terminal_profile_icon(Some(profile.icon));
                            let is_default = default_profile_id.as_ref() == Some(&profile.id);

                            let mut item = ContextMenuItem::action(
                                profile.name.clone(),
                                move |_window, cx| {
                                    let result = store_item.update(cx, |store, cx| {
                                        store.create_terminal_tab(
                                            Some(ws_item.clone()),
                                            Some(profile_id.clone()),
                                            None,
                                            cx,
                                        )
                                    });

                                    if let Err(err) = result {
                                        let msg = tr!(cx, "terminal.new");

                                        overlays_item.toast_err(
                                            msg,
                                            Some(err.to_string().into()),
                                            cx,
                                        );
                                    }
                                },
                            )
                            .with_icon(icon)
                            .with_debug_selector(format!(
                                "welcome-terminal-profile:{}",
                                profile.id.as_str()
                            ));

                            if is_default {
                                item = item.with_badge(tr!(cx, "workspace.default_badge"));
                            }

                            items.push(item);
                        }
                    }

                    items.push(ContextMenuItem::Separator);

                    let overlays_manage = overlays_term_menu.clone();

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
                        .with_debug_selector("welcome-manage-terminal-profiles"),
                    );

                    items
                });

            let term_split_button = div()
                .debug_selector(|| "welcome-terminal-split-button".to_string())
                .flex()
                .items_center()
                .h(split_height)
                .rounded_full()
                .bg(split_bg)
                .child(term_main_btn)
                .child(
                    div()
                        .w(px(1.0))
                        .h(px(16.0))
                        .bg(split_divider)
                        .flex_shrink_0(),
                )
                .child(term_profiles_menu);

            actions = actions
                .child(
                    div()
                        .debug_selector(|| "welcome-start-chat".to_string())
                        .child(
                            Button::new("welcome-start-chat", tr!(cx, "nav.new_chat"))
                                .primary()
                                .icon(IconName::Plus)
                                .on_click(move |_event, _window, cx| {
                                    let result = store_start_chat.update(cx, |store, cx| {
                                        store.create_chat(Some(ws_id_chat.clone()), None, None, cx)
                                    });

                                    if let Err(err) = result {
                                        overlays_start_chat.toast_err(
                                            "Could not start conversation",
                                            Some(err.to_string().into()),
                                            cx,
                                        );
                                    }
                                }),
                        ),
                )
                .child(term_split_button);
        } else {
            actions = actions.child(
                Button::new("welcome-add-workspace", tr!(cx, "workspace.add"))
                    .primary()
                    .icon(IconName::Folder)
                    .on_click(move |_event, _window, cx| {
                        overlays_add.update(cx, |overlays, cx| {
                            overlays.open_add_workspace(cx);
                        });
                    }),
            );
        }

        let mut content = div()
            .flex()
            .flex_col()
            .gap(px(18.0))
            .w_full()
            .max_w(px(560.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(22.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "chat.welcome_title")),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "chat.welcome_subtitle")),
                    ),
            );

        if let Some(ws) = &active_ws {
            let ws_icon = if ws.temporary {
                IconName::FolderClock
            } else {
                IconName::Folder
            };

            let mut card_trailing = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

            if ws.temporary {
                let ws_id_activate = ws.id.clone();
                let store_activate = self.store.clone();
                let overlays_activate = self.overlays.clone();

                card_trailing = card_trailing
                    .child(Badge::new(tr!(cx, "workspace.temporary_badge")).tone(UiTone::Neutral))
                    .child(
                        Button::new("welcome-activate-workspace", tr!(cx, "workspace.activate"))
                            .secondary()
                            .size(UiSize::Sm)
                            .icon(IconName::Check)
                            .on_click(move |_event, _window, cx| {
                                let result = store_activate.update(cx, |store, cx| {
                                    store.activate_workspace(&ws_id_activate, cx)
                                });

                                if let Ok(true) = result {
                                    let msg = tr!(cx, "workspace.activated");

                                    overlays_activate.toast_ok(msg, None, cx);
                                }
                            }),
                    );
            } else {
                card_trailing = card_trailing.child(
                    Badge::new(tr!(cx, "workspace.count", count = workspaces.len()))
                        .tone(UiTone::Neutral),
                );
            }

            content = content.child(
                Card::new().padding(14.0).child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .min_w_0()
                                .child(Icon::new(ws_icon).size(px(15.0)).color(theme.fg_muted))
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_size(px(13.0))
                                        .text_color(theme.fg_secondary)
                                        .child(format!("{}  ({})", ws.name, ws.root_path)),
                                ),
                        )
                        .child(card_trailing),
                ),
            );
        }

        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .size_full()
            .p(px(28.0))
            .child(content.child(actions))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_hibernated_card(
        &self,
        card_debug: &'static str,
        icon: IconName,
        title: SharedString,
        display_title: SharedString,
        subtitle: SharedString,
        primary_badge: Option<String>,
        workspace: Option<&WorkspaceConfig>,
        resume_id: &'static str,
        resume_debug: Option<&'static str>,
        resume_label: SharedString,
        on_resume: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
        close_id: &'static str,
        close_debug: Option<&'static str>,
        close_label: SharedString,
        on_close: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
        _cx: &Context<Self>,
    ) -> impl IntoElement {
        let mut resume_btn = Button::new(resume_id, resume_label)
            .primary()
            .icon(IconName::Play)
            .on_click(on_resume);

        if let Some(sel) = resume_debug {
            resume_btn = resume_btn.debug_selector(move || sel.to_string());
        }

        let mut close_btn = Button::new(close_id, close_label)
            .outline()
            .icon(IconName::X)
            .on_click(on_close);

        if let Some(sel) = close_debug {
            close_btn = close_btn.debug_selector(move || sel.to_string());
        }

        let mut card = StatusPlaceholderCard::new(icon, title)
            .debug_selector(card_debug)
            .display_title(display_title)
            .subtitle(subtitle)
            .action(resume_btn)
            .action(close_btn);

        if let Some(label) = primary_badge {
            card = card.badge(label);
        }

        if let Some(ws) = workspace {
            card = card.badge(ws.name.clone());
        }

        card
    }

    pub(super) fn render_hibernated(
        &self,
        chat: &ChatSummary,
        workspace: Option<&WorkspaceConfig>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let chat_id_resume = chat.chat_id.clone();
        let chat_id_close = chat.chat_id.clone();
        let display_title = display_chat_title(&chat.title, cx);
        let title_for_close = display_title.to_string();
        let store_resume = self.store.clone();
        let this_close = cx.entity().clone();

        let provider_label = self
            .last_slice
            .provider_name
            .clone()
            .unwrap_or_else(|| chat.provider_type.as_str().to_string());

        self.render_hibernated_card(
            "hibernated-chat-card",
            IconName::Moon,
            tr!(cx, "chat.hibernated_title"),
            display_title,
            tr!(cx, "chat.hibernated_subtitle"),
            Some(provider_label),
            workspace,
            "hibernated-resume-btn",
            Some("hibernated-resume-btn"),
            tr!(cx, "chat.resume"),
            move |_event, _window, cx| {
                store_resume.update(cx, |store, cx| store.resume_chat(&chat_id_resume, cx));
            },
            "hibernated-close-btn",
            Some("hibernated-close-btn"),
            tr!(cx, "chat.close_tab"),
            move |_event, _window, cx| {
                let chat_id = chat_id_close.clone();
                let title = title_for_close.clone();

                this_close.update(cx, |this, cx| {
                    this.request_close_hibernated_chat(chat_id, title, cx);
                });
            },
            cx,
        )
    }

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
            if statuses.is_empty() {
                return;
            }

            let _ = store_weak.update(async_cx, |store, cx| {
                store.apply_external_sync_statuses(statuses, cx);
            });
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
                if let Some(state) = this.chat_states.get_mut(&target_chat_id) {
                    state.reloading_external = false;
                }

                this.prune_chat_state_if_empty(&target_chat_id);

                match result {
                    Ok((record, status)) => {
                        this.store.update(cx, |store, cx| {
                            store.apply_external_sync_statuses(vec![status], cx);
                        });

                        let summary = ChatSummary::from(record);

                        this.cached_views.remove(&target_chat_id);
                        this.attach_chat_entry(&summary, cx);

                        if this.active_chat_id.as_ref() == Some(&target_chat_id) {
                            this.sync_composer_for_active_chat(cx);

                            this.composer.update(cx, |composer, cx| {
                                composer.reload_active_chat_history(cx);
                            });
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
                let _ = store_weak.update(async_cx, |store, cx| {
                    store.apply_external_sync_statuses(vec![status], cx);
                });
            }
        });
    }
}
