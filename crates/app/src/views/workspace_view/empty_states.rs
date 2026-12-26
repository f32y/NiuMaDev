//! Welcome empty view, hibernated chat card, and external session sync lifecycle.

use std::time::Instant;

use anyhow::Result;
use gpui::{
    Anchor, App, ClickEvent, Context, Div, Entity, FontWeight, Hsla, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div,
    point, px,
};
use nmd_base::id::{ChatId, TerminalProfileId, WorkspaceId};
use nmd_i18n::tr;
use nmd_protocol::terminal::TerminalProfile;
use nmd_storage::records::WorkspaceConfig;
use nmd_terminal_ui::terminal_profile_icon;
use nmd_ui::{
    ActiveTheme, Badge, Button, Card, ContextMenuItem, Icon, IconName, PopoverMenu,
    StatusPlaceholderCard, UiSize, UiTone, h_between, h_flex, h_stack, v_flex, v_stack,
};

use super::super::ShellOverlayState;
use super::super::settings_helpers::OverlayToastExt;
use super::{EXTERNAL_SYNC_FOCUS_THROTTLE, WorkspaceView};
use crate::app_state::{AppState, ChatSummary, display_chat_title};

pub(super) struct HibernatedCardSpec<'a> {
    pub card_debug: &'static str,
    pub icon: IconName,
    pub title: SharedString,
    pub display_title: SharedString,
    pub subtitle: SharedString,
    pub primary_badge: Option<String>,
    pub workspace: Option<&'a WorkspaceConfig>,
    pub resume_id: &'static str,
    pub resume_debug: Option<&'static str>,
    pub resume_label: SharedString,
    pub close_id: &'static str,
    pub close_debug: Option<&'static str>,
    pub close_label: SharedString,
}

fn open_terminal_tab_with_toast(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    ws_id: WorkspaceId,
    profile_id: Option<TerminalProfileId>,
    cx: &mut App,
) {
    let result = store.update(cx, |s, cx| {
        s.create_terminal_tab(Some(ws_id), profile_id, None, cx)
    });

    if let Err(err) = result {
        let msg = tr!(cx, "terminal.new");
        overlays.toast_err(msg, Some(err.to_string().into()), cx);
    }
}

impl WorkspaceView {
    fn render_welcome_terminal_split(
        &self,
        ws_id: WorkspaceId,
        visible_profiles: Vec<TerminalProfile>,
        default_profile_id: Option<TerminalProfileId>,
        cx: &Context<Self>,
    ) -> Div {
        let theme = cx.theme();
        let (split_bg, split_hover_bg) = (theme.bg_control, theme.bg_control_hover);
        let (split_fg, split_hover_fg) = (theme.fg_secondary, theme.fg_primary);
        let split_height = UiSize::Md.height();
        let (store, overlays) = (self.store.clone(), self.overlays.clone());
        let (store_btn, overlays_btn, ws_btn) = (store.clone(), overlays.clone(), ws_id.clone());

        let term_main_btn = h_stack(6.0)
            .id("welcome-start-terminal")
            .debug_selector(|| "welcome-start-terminal".to_string())
            .h_full()
            .pl(px(14.0))
            .pr(px(11.0))
            .rounded_l_full()
            .cursor_pointer()
            .text_size(UiSize::Md.text_size())
            .font_weight(FontWeight::MEDIUM)
            .text_color(split_fg)
            .hover(move |s| s.bg(split_hover_bg).text_color(split_hover_fg))
            .child(
                Icon::new(IconName::Terminal)
                    .size(UiSize::Md.icon_size())
                    .color(split_fg),
            )
            .child(tr!(cx, "terminal.new"))
            .on_click(move |_, _, cx| {
                open_terminal_tab_with_toast(&store_btn, &overlays_btn, ws_btn.clone(), None, cx);
            });

        let term_profiles_menu = PopoverMenu::new("welcome-terminal-profiles-menu")
            .attach(Anchor::BottomRight)
            .anchor(Anchor::TopRight)
            .offset(point(px(0.0), px(4.0)))
            .min_width(px(220.0))
            .trigger_with_open(move |is_open, _, cx| {
                let t = cx.theme();

                h_flex()
                    .id("welcome-terminal-profiles-trigger")
                    .debug_selector(|| "welcome-terminal-profiles-trigger".to_string())
                    .justify_center()
                    .h(split_height)
                    .pl(px(8.0))
                    .pr(px(10.0))
                    .rounded_r_full()
                    .bg(if is_open {
                        t.bg_control_hover
                    } else {
                        Hsla::transparent_black()
                    })
                    .cursor_pointer()
                    .hover(move |s| s.bg(split_hover_bg))
                    .child(
                        Icon::new(IconName::ChevronDown)
                            .size(px(14.0))
                            .color(if is_open {
                                t.fg_primary
                            } else {
                                t.fg_secondary
                            }),
                    )
            })
            .items(move |_, cx| {
                let make_item = |label: SharedString,
                                 profile_id: Option<TerminalProfileId>,
                                 icon: IconName,
                                 debug_sel: String,
                                 badge: Option<SharedString>| {
                    let (s, o, w) = (store.clone(), overlays.clone(), ws_id.clone());

                    let item = ContextMenuItem::action(label, move |_, cx| {
                        open_terminal_tab_with_toast(&s, &o, w.clone(), profile_id.clone(), cx);
                    })
                    .with_icon(icon)
                    .with_debug_selector(debug_sel);

                    match badge {
                        Some(b) => item.with_badge(b),
                        None => item,
                    }
                };

                let mut items: Vec<_> = if visible_profiles.is_empty() {
                    vec![make_item(
                        tr!(cx, "terminal.default_title"),
                        None,
                        IconName::Terminal,
                        "welcome-terminal-profile:default".to_string(),
                        None,
                    )]
                } else {
                    visible_profiles
                        .iter()
                        .map(|p| {
                            let badge = (default_profile_id.as_ref() == Some(&p.id))
                                .then(|| tr!(cx, "workspace.default_badge"));

                            make_item(
                                SharedString::from(p.name.clone()),
                                Some(p.id.clone()),
                                terminal_profile_icon(Some(p.icon)),
                                format!("welcome-terminal-profile:{}", p.id.as_str()),
                                badge,
                            )
                        })
                        .collect()
                };

                let overlays_manage = overlays.clone();
                items.push(ContextMenuItem::Separator);

                items.push(
                    ContextMenuItem::action(
                        tr!(cx, "workspace.manage_terminal_profiles"),
                        move |_, cx| {
                            overlays_manage.update(cx, |o, cx| o.open_terminal_settings(cx))
                        },
                    )
                    .with_icon(IconName::Settings)
                    .with_debug_selector("welcome-manage-terminal-profiles"),
                );

                items
            });

        h_flex()
            .debug_selector(|| "welcome-terminal-split-button".to_string())
            .h(split_height)
            .rounded_full()
            .bg(split_bg)
            .child(term_main_btn)
            .child(
                div()
                    .w(px(1.0))
                    .h(px(16.0))
                    .bg(theme.border_subtle)
                    .flex_shrink_0(),
            )
            .child(term_profiles_menu)
    }

    fn render_welcome_workspace_card(
        &self,
        ws: &WorkspaceConfig,
        workspace_count: usize,
        cx: &Context<Self>,
    ) -> Card {
        let theme = cx.theme();

        let ws_icon = if ws.temporary {
            IconName::FolderClock
        } else {
            IconName::Folder
        };

        let mut trailing = h_stack(6.0).flex_shrink_0();

        if ws.temporary {
            let (ws_id, store, overlays) =
                (ws.id.clone(), self.store.clone(), self.overlays.clone());

            trailing = trailing
                .child(Badge::new(tr!(cx, "workspace.temporary_badge")).tone(UiTone::Neutral))
                .child(
                    Button::new("welcome-activate-workspace", tr!(cx, "workspace.activate"))
                        .secondary()
                        .size(UiSize::Sm)
                        .icon(IconName::Check)
                        .on_click(move |_, _, cx| {
                            if let Ok(true) =
                                store.update(cx, |s, cx| s.activate_workspace(&ws_id, cx))
                            {
                                let msg = tr!(cx, "workspace.activated");
                                overlays.toast_ok(msg, None, cx);
                            }
                        }),
                );
        } else {
            trailing = trailing.child(
                Badge::new(tr!(cx, "workspace.count", count = workspace_count))
                    .tone(UiTone::Neutral),
            );
        }

        Card::new().padding(14.0).child(
            h_between()
                .gap(px(10.0))
                .child(
                    h_stack(8.0)
                        .min_w_0()
                        .child(Icon::new(ws_icon).size(px(15.0)).color(theme.fg_muted))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(13.0))
                                .text_color(theme.fg_secondary)
                                .child(format!("{}  ({})", ws.name, ws.root_path)),
                        ),
                )
                .child(trailing),
        )
    }

    pub(super) fn render_welcome(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        let (workspace_count, merged_profiles, default_profile_id) = {
            let s = self.store.read(cx);
            (
                s.workspaces().len(),
                s.merged_terminal_profiles(),
                s.effective_default_terminal_profile().map(|p| p.id),
            )
        };

        let active_ws = self.last_slice.active_workspace.clone();
        let mut actions = h_stack(10.0).pt(px(4.0));

        if let Some(ws) = &active_ws {
            let visible_profiles = merged_profiles.into_iter().filter(|p| !p.hidden).collect();

            let split_btn = self.render_welcome_terminal_split(
                ws.id.clone(),
                visible_profiles,
                default_profile_id,
                cx,
            );

            let (store, overlays, ws_id) =
                (self.store.clone(), self.overlays.clone(), ws.id.clone());

            actions = actions
                .child(
                    div()
                        .debug_selector(|| "welcome-start-chat".to_string())
                        .child(
                            Button::new("welcome-start-chat", tr!(cx, "nav.new_chat"))
                                .primary()
                                .icon(IconName::Plus)
                                .on_click(move |_, _, cx| {
                                    if let Err(err) = store.update(cx, |s, cx| {
                                        s.create_chat(Some(ws_id.clone()), None, None, cx)
                                    }) {
                                        overlays.toast_err(
                                            "Could not start conversation",
                                            Some(err.to_string().into()),
                                            cx,
                                        );
                                    }
                                }),
                        ),
                )
                .child(split_btn);
        } else {
            let overlays_add = self.overlays.clone();

            actions = actions.child(
                Button::new("welcome-add-workspace", tr!(cx, "workspace.add"))
                    .primary()
                    .icon(IconName::Folder)
                    .on_click(move |_, _, cx| {
                        overlays_add.update(cx, |o, cx| o.open_add_workspace(cx));
                    }),
            );
        }

        let mut content = v_stack(18.0).w_full().max_w(px(560.0)).child(
            v_stack(6.0)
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
            content = content.child(self.render_welcome_workspace_card(ws, workspace_count, cx));
        }

        v_flex()
            .items_center()
            .justify_center()
            .size_full()
            .p(px(28.0))
            .child(content.child(actions))
    }

    pub(super) fn close_or_confirm_hibernated(
        &self,
        open_confirm: impl FnOnce(&mut ShellOverlayState, &mut Context<ShellOverlayState>),
        close_now: impl FnOnce(&mut AppState, &mut Context<AppState>) -> Result<()>,
        err_title: &'static str,
        cx: &mut Context<Self>,
    ) {
        if self.store.read(cx).preferences().confirm_before_close_tab {
            self.overlays.update(cx, open_confirm);
            return;
        }

        if let Err(err) = self.store.update(cx, close_now) {
            self.overlays
                .toast_err(err_title, Some(SharedString::from(err.to_string())), cx);
        }
    }

    pub(super) fn render_hibernated_card(
        &self,
        spec: HibernatedCardSpec<'_>,
        on_resume: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        on_close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        let with_debug = |mut btn: Button, sel: Option<&'static str>| {
            if let Some(sel) = sel {
                btn = btn.debug_selector(move || sel.to_string());
            }
            btn
        };

        let resume_btn = with_debug(
            Button::new(spec.resume_id, spec.resume_label)
                .primary()
                .icon(IconName::Play)
                .on_click(on_resume),
            spec.resume_debug,
        );

        let close_btn = with_debug(
            Button::new(spec.close_id, spec.close_label)
                .outline()
                .icon(IconName::X)
                .on_click(on_close),
            spec.close_debug,
        );

        let mut card = StatusPlaceholderCard::new(spec.icon, spec.title)
            .debug_selector(spec.card_debug)
            .display_title(spec.display_title)
            .subtitle(spec.subtitle)
            .action(resume_btn)
            .action(close_btn);

        if let Some(label) = spec.primary_badge {
            card = card.badge(label);
        }
        if let Some(ws) = spec.workspace {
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
        let (chat_id_resume, chat_id_close) = (chat.chat_id.clone(), chat.chat_id.clone());
        let display_title = display_chat_title(&chat.title, cx);
        let title_for_close = display_title.to_string();
        let (store_resume, this_close) = (self.store.clone(), cx.entity());

        let provider_label = self
            .last_slice
            .provider_name
            .clone()
            .unwrap_or_else(|| chat.provider_type.as_str().to_string());

        self.render_hibernated_card(
            HibernatedCardSpec {
                card_debug: "hibernated-chat-card",
                icon: IconName::Moon,
                title: tr!(cx, "chat.hibernated_title"),
                display_title,
                subtitle: tr!(cx, "chat.hibernated_subtitle"),
                primary_badge: Some(provider_label),
                workspace,
                resume_id: "hibernated-resume-btn",
                resume_debug: Some("hibernated-resume-btn"),
                resume_label: tr!(cx, "chat.resume"),
                close_id: "hibernated-close-btn",
                close_debug: Some("hibernated-close-btn"),
                close_label: tr!(cx, "chat.close_tab"),
            },
            move |_, _, cx| store_resume.update(cx, |s, cx| s.resume_chat(&chat_id_resume, cx)),
            move |_, _, cx| {
                let (chat_id, title) = (chat_id_close.clone(), title_for_close.clone());

                this_close.update(cx, |this, cx| {
                    this.close_or_confirm_hibernated(
                        |o, cx| o.confirm_close_chat(chat_id.clone(), title.clone(), false, cx),
                        |s, cx| s.close_chat_tab(&chat_id, cx).map(|_| ()),
                        "Failed to close tab",
                        cx,
                    );
                });
            },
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
