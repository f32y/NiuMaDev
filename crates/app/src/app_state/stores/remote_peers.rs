//! Isolated GPUI store for paired remote computers, LAN/Relay discovery, inbound remote activity,
//! and active machine target selection.

use gpui::Context;
use nmd_base::id::{BotId, ChatId, DeviceId};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_remote_core::protocol::RemoteBotSummary;

use crate::app_runtime::{AppRuntime, DesktopRemotePeerEntry, DesktopRemotePeersSnapshot};
use crate::app_state::stores::WatchSnapshotStore;

/// Active execution host targeted by the desktop workbench UI.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum HostTarget {
    #[default]
    Local,
    Remote(DeviceId),
}

/// Standalone L1 GPUI entity isolating remote peer connectivity, catalog, and inbound status
/// from `AppState::data_revision`.
pub struct RemotePeersStore {
    runtime: AppRuntime,
    pub(super) core: WatchSnapshotStore<DesktopRemotePeersSnapshot>,
    active_target: HostTarget,
    selected_remote_chat: Option<(DeviceId, ChatId)>,
    selected_remote_bot: Option<(DeviceId, BotId)>,
    selected_remote_bot_chat_title: Option<String>,
    remote_bot_panel_open: bool,
    remote_bot_panel_maximized: bool,
    remote_bot_detail_revision: u64,
}

impl RemotePeersStore {
    pub fn new(runtime: AppRuntime) -> Self {
        Self {
            runtime,
            core: WatchSnapshotStore::new(DesktopRemotePeersSnapshot::default()),
            active_target: HostTarget::Local,
            selected_remote_chat: None,
            selected_remote_bot: None,
            selected_remote_bot_chat_title: None,
            remote_bot_panel_open: false,
            remote_bot_panel_maximized: false,
            remote_bot_detail_revision: 0,
        }
    }

    pub fn active_target(&self) -> &HostTarget {
        &self.active_target
    }

    pub fn selected_remote_chat(&self) -> Option<&(DeviceId, ChatId)> {
        self.selected_remote_chat.as_ref()
    }

    pub fn selected_remote_bot(&self) -> Option<&(DeviceId, BotId)> {
        self.selected_remote_bot.as_ref()
    }

    pub fn selected_remote_bot_chat_title(&self) -> Option<&str> {
        self.selected_remote_bot_chat_title.as_deref()
    }

    pub fn remote_bot_panel_open(&self) -> bool {
        self.remote_bot_panel_open && self.selected_remote_bot.is_some()
    }

    pub fn remote_bot_panel_maximized(&self) -> bool {
        self.remote_bot_panel_maximized && self.remote_bot_panel_open()
    }

    pub fn remote_bot_detail_revision(&self) -> u64 {
        self.remote_bot_detail_revision
    }

    pub fn peer(&self, host_id: &DeviceId) -> Option<&DesktopRemotePeerEntry> {
        self.core
            .slot
            .value
            .peers
            .iter()
            .find(|peer| &peer.host_id == host_id)
    }

    pub fn remote_bot(&self, host_id: &DeviceId, bot_id: &BotId) -> Option<&RemoteBotSummary> {
        self.peer(host_id)
            .and_then(|peer| peer.bots.iter().find(|bot| &bot.bot_id == bot_id))
    }

    pub fn set_active_target(&mut self, target: HostTarget, cx: &mut Context<Self>) -> bool {
        if self.active_target == target {
            return false;
        }

        self.active_target = target;
        self.selected_remote_bot = None;
        self.selected_remote_bot_chat_title = None;
        self.remote_bot_panel_open = false;
        self.remote_bot_panel_maximized = false;

        if let HostTarget::Remote(ref host_id) = self.active_target
            && self
                .selected_remote_chat
                .as_ref()
                .is_none_or(|(selected_host, _)| selected_host != host_id)
        {
            self.selected_remote_chat = self
                .peer(host_id)
                .and_then(|peer| {
                    peer.chats
                        .iter()
                        .find(|chat| chat.lifecycle == ChatLifecycle::Open)
                })
                .map(|chat| (host_id.clone(), chat.chat_id.clone()));
        }

        self.core.bump_and_notify(cx);

        true
    }

    pub fn select_remote_chat(
        &mut self,
        host_id: DeviceId,
        chat_id: ChatId,
        cx: &mut Context<Self>,
    ) -> bool {
        let next_target = HostTarget::Remote(host_id.clone());
        let next_chat = Some((host_id, chat_id));

        if self.active_target == next_target
            && self.selected_remote_chat == next_chat
            && self.selected_remote_bot.is_none()
        {
            return false;
        }

        self.active_target = next_target;
        self.selected_remote_chat = next_chat;
        self.selected_remote_bot = None;
        self.selected_remote_bot_chat_title = None;
        self.remote_bot_panel_open = false;
        self.remote_bot_panel_maximized = false;
        self.core.bump_and_notify(cx);

        true
    }

    pub fn select_remote_bot_chat(
        &mut self,
        host_id: DeviceId,
        bot_id: BotId,
        chat_id: ChatId,
        chat_title: Option<String>,
        open_panel: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let next_target = HostTarget::Remote(host_id.clone());
        let next_chat = Some((host_id.clone(), chat_id));
        let next_bot = Some((host_id, bot_id));
        let next_open = open_panel || self.remote_bot_panel_open;

        if self.active_target == next_target
            && self.selected_remote_chat == next_chat
            && self.selected_remote_bot == next_bot
            && self.selected_remote_bot_chat_title == chat_title
            && self.remote_bot_panel_open == next_open
        {
            return false;
        }

        self.active_target = next_target;
        self.selected_remote_chat = next_chat;
        self.selected_remote_bot = next_bot;
        self.selected_remote_bot_chat_title = chat_title;
        self.remote_bot_panel_open = next_open;

        if !next_open {
            self.remote_bot_panel_maximized = false;
        }

        self.core.bump_and_notify(cx);

        true
    }

    pub fn set_remote_bot_panel_open(&mut self, open: bool, cx: &mut Context<Self>) -> bool {
        let effective = open && self.selected_remote_bot.is_some();

        if self.remote_bot_panel_open == effective {
            return false;
        }

        self.remote_bot_panel_open = effective;

        if !effective {
            self.remote_bot_panel_maximized = false;
        }

        self.core.bump_and_notify(cx);

        true
    }

    pub fn toggle_remote_bot_panel_open(&mut self, cx: &mut Context<Self>) -> bool {
        let next = !self.remote_bot_panel_open();
        self.set_remote_bot_panel_open(next, cx)
    }

    pub fn toggle_remote_bot_panel_maximized(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.remote_bot_panel_open() {
            return false;
        }

        self.remote_bot_panel_maximized = !self.remote_bot_panel_maximized;
        self.core.bump_and_notify(cx);

        true
    }

    pub fn bump_remote_bot_detail_revision(&mut self, cx: &mut Context<Self>) {
        self.remote_bot_detail_revision = self.remote_bot_detail_revision.wrapping_add(1);
        self.core.bump_and_notify(cx);
    }

    pub fn start_watchers(&mut self, cx: &mut Context<Self>) {
        self.core.stop();

        if let Some(manager) = self.runtime.remote_peers() {
            let initial = manager.snapshot();
            self.apply_snapshot(initial, cx);

            let rx = manager.subscribe();
            self.core.subscribe(rx, cx, |this, snapshot, cx| {
                this.apply_snapshot(snapshot, cx);
            });
        }
    }

    fn apply_snapshot(&mut self, snapshot: DesktopRemotePeersSnapshot, cx: &mut Context<Self>) {
        let mut target_reset = false;

        if let HostTarget::Remote(ref active_id) = self.active_target
            && !snapshot.peers.iter().any(|peer| &peer.host_id == active_id)
        {
            self.active_target = HostTarget::Local;
            self.selected_remote_chat = None;
            self.selected_remote_bot = None;
            self.selected_remote_bot_chat_title = None;
            self.remote_bot_panel_open = false;
            self.remote_bot_panel_maximized = false;
            target_reset = true;
        } else if let Some((ref bot_host_id, ref bot_id)) = self.selected_remote_bot
            && snapshot
                .peers
                .iter()
                .find(|peer| &peer.host_id == bot_host_id)
                .is_some_and(|peer| {
                    peer.connection_state.is_online()
                        && (!peer.bots_enabled
                            || !peer.bots.iter().any(|bot| &bot.bot_id == bot_id))
                })
        {
            self.selected_remote_bot = None;
            self.selected_remote_bot_chat_title = None;
            self.remote_bot_panel_open = false;
            self.remote_bot_panel_maximized = false;
            target_reset = true;
        }

        let changed = self.core.apply(snapshot, cx);

        if target_reset && !changed {
            self.core.bump_and_notify(cx);
        }
    }
}
