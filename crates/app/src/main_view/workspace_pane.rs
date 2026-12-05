//! Primary workspace surface inside the inset canvas: renders `WelcomeEmptyPane`,
//! `HibernatedChatPane`, or the active chat host shell.

use std::cell::Cell;

use gpui::prelude::FluentBuilder;
use gpui::{
    App, Context, Entity, FontWeight, IntoElement, ParentElement, Render, SharedString, Styled,
    Subscription, Window, div, px,
};
use nmt_protocol::chat::ChatPhase;
use nmt_protocol::id::ProviderId;
use nmt_protocol::workspace::WorkspaceConfig;
use nmt_ui::{
    ActiveTheme, Badge, Button, Card, ChoiceCard, Icon, IconName, InsetCanvas, ProviderIcon,
    ProviderLogo, Selectable, Theme, ToastTone, UiLocale, UiSize, UiTone, tr,
};

use super::{INSET_MARGIN, ShellOverlayState};
use crate::app_store::{ActiveContentSlice, AppStore, ChatSummary, MAX_CACHED_BACKGROUND_VIEWS};
use crate::runtime_bridge::DEFAULT_HISTORY_TAIL_SIZE;

pub(crate) struct WorkspacePane {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    last_slice: ActiveContentSlice,
    selected_provider_id: Option<ProviderId>,
    cached_history_count: usize,
    render_count: Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

impl WorkspacePane {
    pub fn new(
        store: Entity<AppStore>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let last_slice = store.read(cx).active_content_slice();
        let selected_provider_id = store.read(cx).default_provider().map(|p| p.id.clone());
        let cached_history_count = load_history_count(&store, &last_slice, cx);

        let store_sub = cx.observe(&store, |this, store, cx| {
            let next = store.read(cx).active_content_slice();

            if this.last_slice != next {
                this.cached_history_count = load_history_count(&store, &next, cx);
                this.last_slice = next;

                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        Self {
            store,
            overlays,
            last_slice,
            selected_provider_id,
            cached_history_count,
            render_count: Cell::new(0),
            _subscriptions: vec![store_sub, theme_sub, locale_sub],
        }
    }

    #[cfg(test)]
    pub(crate) fn render_count(&self) -> usize {
        self.render_count.get()
    }

    fn render_welcome(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let store_ref = self.store.read(cx);
        let workspaces = store_ref.workspaces().to_vec();
        let providers = store_ref.providers().to_vec();
        let active_ws = self.last_slice.active_workspace.clone();

        let chosen_provider = self
            .selected_provider_id
            .clone()
            .or_else(|| store_ref.default_provider().map(|p| p.id.clone()));

        let overlays_add = self.overlays.clone();
        let store_start = self.store.clone();
        let overlays_start = self.overlays.clone();
        let active_ws_id = active_ws.as_ref().map(|ws| ws.id.clone());
        let provider_for_start = chosen_provider.clone();

        let mut provider_grid = div().flex().flex_wrap().gap(px(10.0)).w_full();

        for provider in providers.iter().filter(|p| p.enabled) {
            let is_selected = chosen_provider.as_ref() == Some(&provider.id);
            let provider_id = provider.id.clone();

            provider_grid = provider_grid.child(
                div().w(px(210.0)).child(
                    ChoiceCard::new(
                        SharedString::from(format!("welcome-provider-{}", provider.id.as_str())),
                        provider.name.clone(),
                        provider.kind().as_str(),
                    )
                    .selected(is_selected)
                    .icon(IconName::Bot)
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.selected_provider_id = Some(provider_id.clone());

                        cx.notify();
                    })),
                ),
            );
        }

        let workspace_summary = if let Some(ws) = &active_ws {
            format!("{}  ({})", ws.name, ws.root_path)
        } else if workspaces.is_empty() {
            tr!(cx, "workspace.none").to_string()
        } else {
            workspaces[0].name.clone()
        };

        let mut actions = div().flex().items_center().gap(px(10.0)).pt(px(8.0));

        if active_ws_id.is_some() {
            actions = actions.child(
                Button::new("welcome-start-chat", tr!(cx, "nav.new_chat"))
                    .primary()
                    .icon(IconName::Plus)
                    .on_click(move |_event, _window, cx| {
                        let result = store_start.update(cx, |store, cx| {
                            store.create_chat(
                                active_ws_id.clone(),
                                provider_for_start.clone(),
                                None,
                                cx,
                            )
                        });

                        if let Err(err) = result {
                            overlays_start.update(cx, |overlays, cx| {
                                overlays.push_toast(
                                    ToastTone::Error,
                                    "Could not start conversation",
                                    Some(err.to_string().into()),
                                    cx,
                                );
                            });
                        }
                    }),
            );
        }

        actions = actions.child(
            Button::new("welcome-add-workspace", tr!(cx, "workspace.add"))
                .secondary()
                .icon(IconName::Folder)
                .on_click(move |_event, _window, cx| {
                    overlays_add.update(cx, |overlays, cx| {
                        overlays.open_add_workspace(cx);
                    });
                }),
        );

        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .size_full()
            .p(px(28.0))
            .child(
                div()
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
                    )
                    .child(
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
                                        .child(
                                            Icon::new(IconName::Folder)
                                                .size(px(15.0))
                                                .color(theme.fg_muted),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .text_size(px(13.0))
                                                .text_color(theme.fg_secondary)
                                                .child(workspace_summary),
                                        ),
                                )
                                .child(
                                    Badge::new(tr!(
                                        cx,
                                        "workspace.count",
                                        count = workspaces.len()
                                    ))
                                    .tone(UiTone::Neutral),
                                ),
                        ),
                    )
                    .child(provider_grid)
                    .child(actions),
            )
    }

    fn render_hibernated(
        &self,
        chat: &ChatSummary,
        workspace: Option<&WorkspaceConfig>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let chat_id = chat.chat_id.clone();
        let store_resume = self.store.clone();

        let provider_label = self
            .last_slice
            .provider_name
            .clone()
            .unwrap_or_else(|| chat.provider_kind.as_str().to_string());

        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .size_full()
            .p(px(28.0))
            .child(
                div().w_full().max_w(px(460.0)).child(
                    Card::new().padding(24.0).child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(14.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(px(44.0))
                                    .rounded_full()
                                    .bg(theme.bg_control)
                                    .child(
                                        Icon::new(IconName::Moon)
                                            .size(px(20.0))
                                            .color(theme.fg_secondary),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .text_size(px(16.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.fg_primary)
                                            .child(tr!(cx, "chat.hibernated_title")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .text_color(theme.fg_secondary)
                                            .child(chat.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(theme.fg_muted)
                                            .child(tr!(cx, "chat.hibernated_subtitle")),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(Badge::new(provider_label).tone(UiTone::Neutral))
                                    .when_some(workspace, |row, ws| {
                                        row.child(Badge::new(ws.name.clone()).tone(UiTone::Neutral))
                                    }),
                            )
                            .child(
                                Button::new("hibernated-resume-btn", tr!(cx, "chat.resume"))
                                    .primary()
                                    .icon(IconName::Play)
                                    .on_click(move |_event, _window, cx| {
                                        store_resume.update(cx, |store, cx| {
                                            store.resume_chat(&chat_id, cx);
                                        });
                                    }),
                            ),
                    ),
                ),
            )
    }

    fn render_active_chat_shell(
        &self,
        chat: &ChatSummary,
        workspace: Option<&WorkspaceConfig>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let store_fork = self.store.clone();
        let store_hib = self.store.clone();
        let overlays_fork = self.overlays.clone();
        let chat_id_fork = chat.chat_id.clone();
        let chat_id_hib = chat.chat_id.clone();

        let provider_label = self
            .last_slice
            .provider_name
            .clone()
            .unwrap_or_else(|| chat.provider_kind.as_str().to_string());

        let (phase_label, phase_tone) = match chat.phase {
            ChatPhase::Idle | ChatPhase::Ready => (tr!(cx, "chat.phase_ready"), UiTone::Neutral),
            ChatPhase::Starting | ChatPhase::Replaying => {
                (tr!(cx, "chat.phase_starting"), UiTone::Accent)
            }
            ChatPhase::Prompting => (tr!(cx, "chat.phase_working"), UiTone::Accent),
            ChatPhase::Cancelling => (tr!(cx, "chat.phase_stopping"), UiTone::Warn),
            ChatPhase::AwaitingPermission => (tr!(cx, "chat.phase_waiting_approval"), UiTone::Warn),
            ChatPhase::AuthRequired => (tr!(cx, "chat.phase_auth_required"), UiTone::Warn),
            ChatPhase::Error => (tr!(cx, "chat.phase_error"), UiTone::Danger),
            ChatPhase::Closed => (tr!(cx, "chat.phase_closed"), UiTone::Neutral),
        };

        let runtime_badge = if self.last_slice.runtime_ready {
            Badge::new(tr!(cx, "chat.runtime_connected")).tone(UiTone::Ok)
        } else if self.last_slice.runtime_error.is_some() {
            Badge::new(tr!(cx, "chat.runtime_local_only")).tone(UiTone::Warn)
        } else {
            Badge::new(tr!(cx, "chat.runtime_starting")).tone(UiTone::Neutral)
        };

        let logo = ProviderLogo::resolve(Some(chat.provider_kind), None);

        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .size_full()
            .p(px(28.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(16.0))
                    .w_full()
                    .max_w(px(640.0))
                    .child(
                        Card::new().padding(20.0).child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(14.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(10.0))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(10.0))
                                                .min_w_0()
                                                .child(ProviderIcon::new(logo).size(px(20.0)))
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .text_ellipsis()
                                                        .text_size(px(16.0))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(theme.fg_primary)
                                                        .child(chat.title.clone()),
                                                ),
                                        )
                                        .child(Badge::new(phase_label).tone(phase_tone)),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(Badge::new(provider_label).tone(UiTone::Accent))
                                        .child(runtime_badge)
                                        .child(
                                            Badge::new(tr!(
                                                cx,
                                                "chat.persisted_items",
                                                count = self.cached_history_count
                                            ))
                                            .tone(UiTone::Neutral),
                                        )
                                        .child(
                                            Badge::new(tr!(
                                                cx,
                                                "chat.lru_slots",
                                                used = self.last_slice.cached_background_views,
                                                max = MAX_CACHED_BACKGROUND_VIEWS
                                            ))
                                            .tone(UiTone::Neutral),
                                        ),
                                )
                                .child(
                                    div().text_size(px(12.0)).text_color(theme.fg_muted).child(
                                        workspace
                                            .map(|ws| ws.root_path.clone())
                                            .unwrap_or_else(|| chat.cwd.clone()),
                                    ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .pt(px(4.0))
                                        .child(
                                            Button::new("chat-shell-fork", tr!(cx, "chat.fork"))
                                                .size(UiSize::Sm)
                                                .secondary()
                                                .icon(IconName::GitFork)
                                                .on_click(move |_event, _window, cx| {
                                                    let result =
                                                        store_fork.update(cx, |store, cx| {
                                                            store.fork_chat(&chat_id_fork, cx)
                                                        });

                                                    if let Err(err) = result {
                                                        overlays_fork.update(cx, |overlays, cx| {
                                                            overlays.push_toast(
                                                                ToastTone::Error,
                                                                "Fork failed",
                                                                Some(err.to_string().into()),
                                                                cx,
                                                            );
                                                        });
                                                    }
                                                }),
                                        )
                                        .child(
                                            Button::new(
                                                "chat-shell-hibernate",
                                                tr!(cx, "chat.hibernate"),
                                            )
                                            .size(UiSize::Sm)
                                            .ghost()
                                            .icon(IconName::Moon)
                                            .on_click(
                                                move |_event, _window, cx| {
                                                    store_hib.update(cx, |store, cx| {
                                                        store.hibernate_chat(&chat_id_hib, cx);
                                                    });
                                                },
                                            ),
                                        ),
                                ),
                        ),
                    ),
            )
    }
}

impl Render for WorkspacePane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

        let body = match &self.last_slice.active_chat {
            None => self.render_welcome(cx).into_any_element(),
            Some(chat) if chat.hibernated => self
                .render_hibernated(chat, self.last_slice.active_workspace.as_ref(), cx)
                .into_any_element(),
            Some(chat) => self
                .render_active_chat_shell(chat, self.last_slice.active_workspace.as_ref(), cx)
                .into_any_element(),
        };

        div()
            .size_full()
            .pr(px(INSET_MARGIN))
            .pb(px(INSET_MARGIN))
            .bg(cx.theme().bg_frame)
            .child(InsetCanvas::new().child(body))
    }
}

fn load_history_count(store: &Entity<AppStore>, slice: &ActiveContentSlice, cx: &App) -> usize {
    let Some(chat) = &slice.active_chat else {
        return 0;
    };

    store
        .read(cx)
        .bridge()
        .load_history_tail(&chat.chat_id, DEFAULT_HISTORY_TAIL_SIZE)
        .map_or(0, |page| page.total_items)
}
