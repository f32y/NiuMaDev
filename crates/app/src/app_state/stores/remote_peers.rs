//! Isolated GPUI store for paired remote computers, LAN/Relay discovery, inbound remote activity,
//! and active machine target selection.

use gpui::Context;
use nmd_base::id::{ChatId, DeviceId};
use nmd_protocol::workspace::ChatLifecycle;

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
}

impl RemotePeersStore {
    pub fn new(runtime: AppRuntime) -> Self {
        Self {
            runtime,
            core: WatchSnapshotStore::new(DesktopRemotePeersSnapshot::default()),
            active_target: HostTarget::Local,
            selected_remote_chat: None,
        }
    }

    pub fn active_target(&self) -> &HostTarget {
        &self.active_target
    }

    pub fn selected_remote_chat(&self) -> Option<&(DeviceId, ChatId)> {
        self.selected_remote_chat.as_ref()
    }

    pub fn peer(&self, host_id: &DeviceId) -> Option<&DesktopRemotePeerEntry> {
        self.core
            .slot
            .value
            .peers
            .iter()
            .find(|peer| &peer.host_id == host_id)
    }

    pub fn set_active_target(&mut self, target: HostTarget, cx: &mut Context<Self>) -> bool {
        if self.active_target == target {
            return false;
        }

        self.active_target = target;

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

        if self.active_target == next_target && self.selected_remote_chat == next_chat {
            return false;
        }

        self.active_target = next_target;
        self.selected_remote_chat = next_chat;
        self.core.bump_and_notify(cx);

        true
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
            target_reset = true;
        }

        let changed = self.core.apply(snapshot, cx);

        if target_reset && !changed {
            self.core.bump_and_notify(cx);
        }
    }
}
