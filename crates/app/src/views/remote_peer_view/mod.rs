//! Dedicated remote computer control surface mounted inside `MainView` when `HostTarget::Remote`
//! is active, allowing desktop-to-desktop chat, files, Git, bot, and Task Feed control without
//! mutating local `AppState::data_revision`.

mod files_pane;
mod git_pane;
mod workbench_pane;

use gpui::prelude::FluentBuilder;
use gpui::{
    AppContext, Context, Entity, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Task, Window, div, px,
};
use gpui_tokio::Tokio;
use nmd_base::id::{BotId, ChatId, DeviceId, ProviderId, WorkspaceId};
use nmd_protocol::chat::{ChatSnapshot, TranscriptItem, effective_chat_title};
use nmd_remote_core::protocol::{PromptSubmitIntent, RemoteCommand, RemoteFeedBlocker};
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Divider, Icon, IconName, SegmentedControl, StyledExt,
    TextInputView, Theme, UiSize, UiTone, h_between_gap, h_stack, text_el, trunc_text, v_flex,
    v_stack,
};

use self::files_pane::RemoteFilesState;
use self::git_pane::RemoteGitState;
use self::workbench_pane::RemoteWorkbenchState;
use crate::app_runtime::DesktopRemotePeerEntry;
use crate::app_state::{AppState, HostTarget, RemotePeersStore, RemoteSurfaceKind};
use crate::views::ShellOverlayState;
use crate::views::shell_overlays::OverlayToastExt;
use crate::views::view_helpers::remote_peer_connection_badge;

pub(crate) struct RemotePeerView {
    store: Entity<AppState>,
    remote_peers: Entity<RemotePeersStore>,
    overlays: Entity<ShellOverlayState>,
    prompt_input: Entity<TextInputView>,
    loaded_host_id: Option<DeviceId>,
    loaded_chat_key: Option<(DeviceId, ChatId)>,
    loaded_snapshot: Option<ChatSnapshot>,
    loading_chat: bool,
    sending_prompt: bool,
    load_task: Option<Task<()>>,
    files: RemoteFilesState,
    git: RemoteGitState,
    workbench: RemoteWorkbenchState,
    active: bool,
    last_revision: u64,
    _subscriptions: Vec<Subscription>,
}

impl RemotePeerView {
    pub(crate) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let remote_peers = store.read(cx).remote_peers_store().clone();
        let prompt_input =
            cx.new(|cx| TextInputView::with_rounded("Send prompt to remote computer...", "", cx));

        let (active, last_revision) = {
            let rp = remote_peers.read(cx);
            (
                matches!(rp.active_target(), HostTarget::Remote(_)),
                rp.revision(),
            )
        };

        let peers_sub = cx.observe(&remote_peers, |this, rp, cx| {
            let rp_ref = rp.read(cx);
            let rev = rp_ref.revision();

            if rev == this.last_revision {
                return;
            }

            this.last_revision = rev;
            let next_active = matches!(rp_ref.active_target(), HostTarget::Remote(_));
            this.active = next_active;

            if !next_active {
                this.load_task = None;
                this.files.cancel_tasks();
                this.git.cancel_tasks();
                this.workbench.cancel_tasks();
                return;
            }

            this.sync_active_peer_state(cx);
            cx.notify();
        });

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if this.active {
                cx.notify();
            }
        });

        let files = RemoteFilesState::new(cx);
        let git = RemoteGitState::new(cx);
        let workbench = RemoteWorkbenchState::new(cx);

        let mut view = Self {
            store,
            remote_peers,
            overlays,
            prompt_input,
            loaded_host_id: None,
            loaded_chat_key: None,
            loaded_snapshot: None,
            loading_chat: false,
            sending_prompt: false,
            load_task: None,
            files,
            git,
            workbench,
            active,
            last_revision,
            _subscriptions: vec![peers_sub, theme_sub],
        };
        view.sync_active_peer_state(cx);

        view
    }

    fn sync_active_peer_state(&mut self, cx: &mut Context<Self>) {
        let (target_host, surface, peer_snapshot) = {
            let rp = self.remote_peers.read(cx);

            let target_host = match rp.active_target() {
                HostTarget::Remote(id) => Some(id.clone()),
                HostTarget::Local => None,
            };

            let peer = target_host.as_ref().and_then(|id| rp.peer(id).cloned());
            (target_host, rp.active_surface(), peer)
        };

        if target_host != self.loaded_host_id {
            self.loaded_host_id = target_host;
            self.files.reset_for_host();
            self.git.reset_for_host();
            self.workbench.reset_for_host();
        }

        self.sync_selected_chat(cx);

        if let Some(peer) = peer_snapshot {
            match surface {
                RemoteSurfaceKind::Files => self.ensure_files_loaded(&peer, cx),
                RemoteSurfaceKind::Git => self.ensure_git_loaded(&peer, cx),
                RemoteSurfaceKind::Workbench => self.ensure_workbench_loaded(&peer, cx),
                _ => {}
            }
        }
    }

    fn sync_selected_chat(&mut self, cx: &mut Context<Self>) {
        let target_key = self.remote_peers.read(cx).selected_remote_chat().cloned();

        if target_key == self.loaded_chat_key {
            return;
        }

        self.loaded_chat_key = target_key.clone();
        self.loaded_snapshot = None;
        self.load_task = None;

        if let Some((host_id, chat_id)) = target_key {
            self.load_remote_chat(host_id, chat_id, cx);
        }
    }

    fn load_remote_chat(&mut self, host_id: DeviceId, chat_id: ChatId, cx: &mut Context<Self>) {
        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        self.loading_chat = true;
        let expected_key = (host_id.clone(), chat_id.clone());
        let task = Tokio::spawn(cx, async move {
            manager.get_chat_snapshot(host_id, chat_id, Some(60)).await
        });

        self.load_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;

            let _ = this.update(cx, |this, cx| {
                if this.loaded_chat_key.as_ref() != Some(&expected_key) {
                    return;
                }

                this.loading_chat = false;
                this.load_task = None;

                match result {
                    Ok(Ok(snapshot)) => {
                        this.loaded_snapshot = Some(snapshot);
                    }
                    Ok(Err(err)) => {
                        this.overlays.toast_err(err.to_string(), None, cx);
                    }
                    Err(err) => {
                        this.overlays.toast_err(err.to_string(), None, cx);
                    }
                }

                cx.notify();
            });
        }));
    }

    fn submit_prompt(&mut self, cx: &mut Context<Self>) {
        if self.sending_prompt {
            return;
        }

        let Some((host_id, chat_id)) = self.loaded_chat_key.clone() else {
            return;
        };

        let text = self.prompt_input.read(cx).text().trim().to_string();

        if text.is_empty() {
            return;
        }

        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        self.sending_prompt = true;
        self.prompt_input
            .update(cx, |input, cx| input.set_value("", cx));
        cx.notify();

        let host_reload = host_id.clone();
        let chat_reload = chat_id.clone();

        let task = Tokio::spawn(cx, async move {
            manager
                .request(
                    host_id,
                    RemoteCommand::PromptSubmit {
                        chat_id,
                        text,
                        attachments: Vec::new(),
                        references: Vec::new(),
                        intent: PromptSubmitIntent::Auto,
                    },
                )
                .await
        });

        cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| {
                this.sending_prompt = false;

                match res {
                    Ok(Ok(_)) => {
                        this.load_remote_chat(host_reload, chat_reload, cx);
                    }
                    Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                    Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
                }

                cx.notify();
            });
        })
        .detach();
    }

    fn cancel_turn(&mut self, cx: &mut Context<Self>) {
        let Some((host_id, chat_id)) = self.loaded_chat_key.clone() else {
            return;
        };
        self.run_remote_command(host_id, RemoteCommand::TurnCancel { chat_id }, cx);
    }

    fn create_remote_chat(
        &mut self,
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        provider_id: ProviderId,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        let host_select = host_id.clone();

        let task = Tokio::spawn(cx, async move {
            let val = manager
                .request(
                    host_id,
                    RemoteCommand::ChatCreate {
                        workspace_id,
                        provider_id,
                        title: None,
                    },
                )
                .await?;
            let chat_id = val.get("chatId").and_then(|v| v.as_str()).map(ChatId::from);
            Ok::<_, nmd_remote::RemoteTransportError>(chat_id)
        });

        cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| match res {
                Ok(Ok(Some(chat_id))) => {
                    this.remote_peers.update(cx, |rp, cx| {
                        rp.select_remote_chat(host_select.clone(), chat_id.clone(), cx);
                    });
                    this.load_remote_chat(host_select, chat_id, cx);
                }
                Ok(Ok(None)) => {}
                Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
            });
        })
        .detach();
    }

    fn toggle_remote_bot_paused(
        &mut self,
        host_id: DeviceId,
        bot_id: BotId,
        paused: bool,
        cx: &mut Context<Self>,
    ) {
        self.run_remote_command(host_id, RemoteCommand::BotSetPaused { bot_id, paused }, cx);
    }

    fn respond_permission(
        &mut self,
        host_id: DeviceId,
        chat_id: ChatId,
        request_id: String,
        option_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.run_remote_command(
            host_id,
            RemoteCommand::PermissionRespond {
                chat_id,
                request_id,
                option_id,
            },
            cx,
        );
    }

    fn run_remote_command(
        &mut self,
        host_id: DeviceId,
        command: RemoteCommand,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        let task = Tokio::spawn(cx, async move { manager.request(host_id, command).await });

        cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| match res {
                Ok(Ok(_)) => {
                    if let Some((h, c)) = this.loaded_chat_key.clone() {
                        this.load_remote_chat(h, c, cx);
                    }
                }
                Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
            });
        })
        .detach();
    }

    fn render_peer_sidebar(
        &self,
        peer: &DesktopRemotePeerEntry,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let hover_bg = theme.sidebar_hover;

        let selected_chat_id = self
            .loaded_chat_key
            .as_ref()
            .filter(|(h, _)| h == &peer.host_id)
            .map(|(_, c)| c.clone());

        let mut col = v_stack(12.0).w(px(270.0)).flex_shrink_0().p(px(12.0));

        // Workspaces + quick New Chat
        let default_provider = peer
            .providers
            .iter()
            .find(|p| p.enabled)
            .or_else(|| peer.providers.first())
            .map(|p| p.id.clone());

        let mut ws_section = v_stack(4.0)
            .child(text_el(11.5, theme.fg_muted, "WORKSPACES").font_weight(FontWeight::SEMIBOLD));

        if peer.workspaces.is_empty() {
            ws_section = ws_section.child(text_el(12.0, theme.fg_muted, "No workspaces"));
        } else {
            for ws in &peer.workspaces {
                let host_id = peer.host_id.clone();
                let ws_id = ws.id.clone();
                let provider_id = ws
                    .default_provider_id
                    .clone()
                    .or_else(|| default_provider.clone());

                let mut row = h_between_gap(6.0).px(px(6.0)).py(px(4.0)).child(
                    h_stack(6.0)
                        .flex_min_w_0()
                        .child(
                            Icon::new(IconName::Folder)
                                .size(px(13.0))
                                .color(theme.fg_muted),
                        )
                        .child(trunc_text(12.5, theme.fg_primary, ws.name.clone())),
                );

                if let Some(pid) = provider_id {
                    row = row.child(
                        Button::new(
                            SharedString::from(format!("remote-new-chat-{}", ws.id.as_str())),
                            "New",
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .icon(IconName::Plus)
                        .on_click(cx.listener(
                            move |this, _ev, _window, cx| {
                                this.create_remote_chat(
                                    host_id.clone(),
                                    ws_id.clone(),
                                    pid.clone(),
                                    cx,
                                );
                            },
                        )),
                    );
                }

                ws_section = ws_section.child(row);
            }
        }

        col = col.child(ws_section);

        // Remote Chats
        let mut chats_section = v_stack(4.0)
            .child(text_el(11.5, theme.fg_muted, "CHATS").font_weight(FontWeight::SEMIBOLD));

        if peer.chats.is_empty() {
            chats_section = chats_section.child(text_el(12.0, theme.fg_muted, "No active chats"));
        } else {
            for chat in &peer.chats {
                let is_selected = selected_chat_id.as_ref() == Some(&chat.chat_id);
                let host_id = peer.host_id.clone();
                let chat_id = chat.chat_id.clone();
                let title = effective_chat_title(chat.custom_title.as_deref(), &chat.title)
                    .unwrap_or("Untitled Chat");

                let row = h_between_gap(6.0)
                    .id(SharedString::from(format!(
                        "remote-chat-{}",
                        chat.chat_id.as_str()
                    )))
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .bg(if is_selected {
                        theme.sidebar_selected
                    } else {
                        Hsla::transparent_black()
                    })
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.remote_peers.update(cx, |rp, cx| {
                            rp.select_remote_chat(host_id.clone(), chat_id.clone(), cx);
                        });
                    }))
                    .child(trunc_text(12.5, theme.fg_primary, title.to_string()));

                chats_section = chats_section.child(row);
            }
        }

        col = col.child(Divider::horizontal()).child(chats_section);

        // Remote Bots
        if peer.bots_enabled || !peer.bots.is_empty() {
            let mut bots_section = v_stack(4.0)
                .child(text_el(11.5, theme.fg_muted, "BOTS").font_weight(FontWeight::SEMIBOLD));

            for bot in &peer.bots {
                let host_id = peer.host_id.clone();
                let bot_id = bot.bot_id.clone();
                let next_paused = !bot.paused;

                let row = h_between_gap(6.0)
                    .px(px(6.0))
                    .py(px(4.0))
                    .child(
                        h_stack(6.0)
                            .flex_min_w_0()
                            .child(
                                Icon::new(IconName::Bot)
                                    .size(px(13.0))
                                    .color(theme.fg_muted),
                            )
                            .child(trunc_text(12.5, theme.fg_primary, bot.name.clone())),
                    )
                    .child(
                        Button::new(
                            SharedString::from(format!(
                                "remote-bot-toggle-{}",
                                bot.bot_id.as_str()
                            )),
                            if bot.paused { "Resume" } else { "Pause" },
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .on_click(cx.listener(
                            move |this, _ev, _window, cx| {
                                this.toggle_remote_bot_paused(
                                    host_id.clone(),
                                    bot_id.clone(),
                                    next_paused,
                                    cx,
                                );
                            },
                        )),
                    );
                bots_section = bots_section.child(row);
            }

            col = col.child(Divider::horizontal()).child(bots_section);
        }

        col
    }

    fn render_chat_pane(
        &self,
        peer: &DesktopRemotePeerEntry,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();

        let mut body = v_flex()
            .flex_min_w_0()
            .flex_1()
            .h_full()
            .p(px(16.0))
            .gap(px(12.0));

        // Surface any pending blockers for this peer from the synced feed without allocating
        // when there are no blockers.
        let rp = self.remote_peers.read(cx);

        for item in rp
            .snapshot()
            .feed
            .iter()
            .filter(|f| f.host_id == peer.host_id)
        {
            if let Some(RemoteFeedBlocker::Permission {
                request_id,
                title,
                options,
                ..
            }) = &item.entry.blocker
            {
                let host_allow = peer.host_id.clone();
                let host_deny = peer.host_id.clone();
                let chat_allow = item.entry.chat.chat_id.clone();
                let chat_deny = item.entry.chat.chat_id.clone();
                let req_allow = request_id.clone();
                let req_deny = request_id.clone();
                let first_opt = options.first().map(|o| o.option_id.clone());

                let card = h_between_gap(12.0)
                    .px(px(12.0))
                    .py(px(10.0))
                    .rounded(px(8.0))
                    .bg(theme.bg_panel)
                    .border_1()
                    .border_color(theme.accent)
                    .child(
                        v_stack(2.0)
                            .flex_min_w_0()
                            .child(
                                text_el(
                                    12.5,
                                    theme.fg_primary,
                                    format!("Approval Needed: {title}"),
                                )
                                .font_weight(FontWeight::MEDIUM),
                            )
                            .child(text_el(11.5, theme.fg_muted, item.entry.chat.title.clone())),
                    )
                    .child(
                        h_stack(6.0)
                            .child(
                                Button::new(
                                    SharedString::from(format!("remote-approve-{request_id}")),
                                    "Approve",
                                )
                                .size(UiSize::Xs)
                                .primary()
                                .on_click(cx.listener(
                                    move |this, _ev, _window, cx| {
                                        this.respond_permission(
                                            host_allow.clone(),
                                            chat_allow.clone(),
                                            req_allow.clone(),
                                            first_opt.clone(),
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(
                                Button::new(
                                    SharedString::from(format!("remote-deny-{request_id}")),
                                    "Deny",
                                )
                                .size(UiSize::Xs)
                                .secondary()
                                .on_click(cx.listener(
                                    move |this, _ev, _window, cx| {
                                        this.respond_permission(
                                            host_deny.clone(),
                                            chat_deny.clone(),
                                            req_deny.clone(),
                                            None,
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    );
                body = body.child(card);
            }
        }

        // Transcript viewport
        let mut transcript_col = v_stack(10.0).w_full().min_w_0();

        if self.loading_chat {
            transcript_col =
                transcript_col.child(text_el(12.5, theme.fg_muted, "Loading remote chat..."));
        } else if let Some(snapshot) = &self.loaded_snapshot {
            if snapshot.items.is_empty() {
                transcript_col =
                    transcript_col.child(text_el(12.5, theme.fg_muted, "No messages yet."));
            } else {
                for item in &snapshot.items {
                    if let Some((role, preview)) = summarize_transcript_item(item) {
                        transcript_col = transcript_col.child(
                            v_stack(4.0)
                                .px(px(12.0))
                                .py(px(8.0))
                                .rounded(px(8.0))
                                .bg(theme.bg_panel)
                                .child(
                                    text_el(11.0, theme.fg_muted, role)
                                        .font_weight(FontWeight::SEMIBOLD),
                                )
                                .child(text_el(13.0, theme.fg_primary, preview)),
                        );
                    }
                }
            }
        } else {
            transcript_col = transcript_col.child(text_el(
                13.0,
                theme.fg_muted,
                "Select a remote chat from the left or create a new one.",
            ));
        }

        let scroll_area = div()
            .id("remote-chat-transcript-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .child(transcript_col);

        let composer = h_stack(8.0)
            .w_full()
            .child(div().flex_1().min_w_0().child(self.prompt_input.clone()))
            .child(
                Button::new("remote-prompt-send", "Send")
                    .size(UiSize::Sm)
                    .primary()
                    .icon(IconName::ArrowUp)
                    .disabled(self.loaded_chat_key.is_none() || self.sending_prompt)
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.submit_prompt(cx);
                    })),
            )
            .child(
                Button::new("remote-turn-cancel", "Stop")
                    .size(UiSize::Sm)
                    .secondary()
                    .icon(IconName::Square)
                    .disabled(self.loaded_chat_key.is_none())
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.cancel_turn(cx);
                    })),
            );

        body.child(scroll_area)
            .child(Divider::horizontal())
            .child(composer)
    }
}

impl Render for RemotePeerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let rp = self.remote_peers.read(cx);
        let active_surface = rp.active_surface();
        let target = rp.active_target().clone();

        let peer = match target {
            HostTarget::Remote(ref host_id) => rp.peer(host_id).cloned(),
            HostTarget::Local => None,
        };

        let Some(peer) = peer else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .bg(theme.bg_canvas)
                .child(text_el(
                    13.0,
                    theme.fg_muted,
                    "No remote computer selected.",
                ))
                .into_any_element();
        };

        let (conn_label, conn_tone) = remote_peer_connection_badge(&peer.connection_state);

        let host_refresh = peer.host_id.clone();
        let rp_for_surface = self.remote_peers.clone();

        let surface_selector = SegmentedControl::for_value(
            "remote-surface-tabs",
            &[
                (RemoteSurfaceKind::Chat, SharedString::new_static("Chat")),
                (RemoteSurfaceKind::Files, SharedString::new_static("Files")),
                (RemoteSurfaceKind::Git, SharedString::new_static("Git")),
                (
                    RemoteSurfaceKind::Workbench,
                    SharedString::new_static("Workbench"),
                ),
            ],
            match active_surface {
                RemoteSurfaceKind::Files => RemoteSurfaceKind::Files,
                RemoteSurfaceKind::Git => RemoteSurfaceKind::Git,
                RemoteSurfaceKind::Workbench => RemoteSurfaceKind::Workbench,
                _ => RemoteSurfaceKind::Chat,
            },
            move |next_surface, _window, cx| {
                rp_for_surface.update(cx, |rp, cx| {
                    rp.set_active_surface(next_surface, cx);
                });
            },
        )
        .compact(true);

        let header = h_between_gap(12.0)
            .w_full()
            .px(px(16.0))
            .py(px(10.0))
            .bg(theme.bg_panel)
            .border_b_1()
            .border_color(theme.accent)
            .child(
                h_stack(8.0)
                    .child(
                        Icon::new(IconName::Monitor)
                            .size(px(15.0))
                            .color(theme.accent),
                    )
                    .child(
                        text_el(
                            13.5,
                            theme.fg_primary,
                            format!("Remote: {}", peer.host_name),
                        )
                        .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(Badge::new(conn_label).tone(conn_tone))
                    .when(peer.is_mutual, |el| {
                        el.child(Badge::new("Mutual").tone(UiTone::Accent))
                    }),
            )
            .child(surface_selector)
            .child(
                h_stack(8.0)
                    .child(
                        Button::new("remote-peer-refresh", "Refresh")
                            .size(UiSize::Xs)
                            .secondary()
                            .icon(IconName::RefreshCw)
                            .on_click(cx.listener(move |this, _ev, _window, cx| {
                                if let Some(mgr) = this.store.read(cx).runtime().remote_peers() {
                                    mgr.refresh_peer(host_refresh.clone());
                                }

                                if let Some((h, c)) = this.loaded_chat_key.clone() {
                                    this.load_remote_chat(h, c, cx);
                                }

                                if let Some(ws_id) = this.files.workspace_id.clone() {
                                    let cur = this.files.current_dir.clone();
                                    this.load_remote_dir(host_refresh.clone(), ws_id, cur, cx);
                                }

                                if let Some(ws_id) = this.git.workspace_id.clone() {
                                    this.load_remote_git_status(host_refresh.clone(), ws_id, cx);
                                }

                                if this.workbench.diagnostics.is_some() {
                                    this.load_remote_workbench(host_refresh.clone(), cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("remote-back-local", "Back to Local")
                            .size(UiSize::Xs)
                            .primary()
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.remote_peers.update(cx, |rp, cx| {
                                    rp.set_active_target(HostTarget::Local, cx);
                                });
                            })),
                    ),
            );

        let body = match active_surface {
            RemoteSurfaceKind::Files => self.render_files_surface(&peer, cx).into_any_element(),
            RemoteSurfaceKind::Git => self.render_git_surface(&peer, cx).into_any_element(),
            RemoteSurfaceKind::Workbench => {
                self.render_workbench_surface(&peer, cx).into_any_element()
            }
            _ => div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(self.render_peer_sidebar(&peer, cx))
                .child(div().w(px(1.0)).h_full().bg(theme.border_subtle))
                .child(self.render_chat_pane(&peer, cx))
                .into_any_element(),
        };

        v_flex()
            .size_full()
            .bg(theme.bg_canvas)
            .child(header)
            .child(body)
            .into_any_element()
    }
}

fn summarize_transcript_item(item: &TranscriptItem) -> Option<(&'static str, String)> {
    match item {
        TranscriptItem::UserMessage(msg) => Some(("You", msg.text.clone())),
        TranscriptItem::AssistantMessage(msg) => Some(("Assistant", msg.text.clone())),
        TranscriptItem::Notice(notice) => Some(("Notice", notice.message.clone())),
        TranscriptItem::ToolCall(tool) => Some(("Tool", tool.title.clone())),
        _ => None,
    }
}
