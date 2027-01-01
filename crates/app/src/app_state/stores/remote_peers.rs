//! Isolated GPUI store for paired remote computers, LAN discovery, inbound remote activity,
//! active machine target selection, and interactive mutual-pairing approval prompts.

use gpui::{Context, Task};
use nmd_base::id::{ChatId, DeviceId};
use nmd_remote::PairingApprovalRequest;
use nmd_remote_core::protocol::RemoteDevicePlatform;
use tokio::sync::{mpsc, oneshot};

use crate::app_runtime::{AppRuntime, DesktopRemotePeerEntry, DesktopRemotePeersSnapshot};
use crate::app_state::stores::WatchSnapshotStore;

/// Active execution host targeted by the desktop workbench UI.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum HostTarget {
    #[default]
    Local,
    Remote(DeviceId),
}

/// Extensible surface kind rendered when targeting a remote computer.
///
/// Additional surfaces such as interactive PTY (`Terminal`) can extend this enum without
/// changing the surrounding peer routing model.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RemoteSurfaceKind {
    #[default]
    Chat,
    SideChat,
    Files,
    Git,
    Workbench,
    Bot,
    Settings,
}

/// Pending host-side mutual pairing approval awaiting user confirmation with 6-digit SAS code.
pub struct PendingPairingApproval {
    pub device_id: DeviceId,
    pub device_name: String,
    pub platform: RemoteDevicePlatform,
    pub sas_code: String,
    pub mutual: bool,
    respond: Option<oneshot::Sender<bool>>,
}

impl PendingPairingApproval {
    fn from_request(req: PairingApprovalRequest) -> Self {
        Self {
            device_id: req.device_id,
            device_name: req.device_name,
            platform: req.platform,
            sas_code: req.sas_code,
            mutual: req.mutual,
            respond: Some(req.respond),
        }
    }

    fn resolve(&mut self, approved: bool) {
        if let Some(tx) = self.respond.take() {
            let _ = tx.send(approved);
        }
    }
}

impl Drop for PendingPairingApproval {
    fn drop(&mut self) {
        self.resolve(false);
    }
}

/// Standalone L1 GPUI entity isolating remote peer connectivity, catalog, and inbound status
/// from `AppState::data_revision`.
pub struct RemotePeersStore {
    runtime: AppRuntime,
    pub(super) core: WatchSnapshotStore<DesktopRemotePeersSnapshot>,
    active_target: HostTarget,
    active_surface: RemoteSurfaceKind,
    selected_remote_chat: Option<(DeviceId, ChatId)>,
    pending_approval: Option<PendingPairingApproval>,
    approval_task: Option<Task<()>>,
}

impl RemotePeersStore {
    pub fn new(runtime: AppRuntime) -> Self {
        Self {
            runtime,
            core: WatchSnapshotStore::new(DesktopRemotePeersSnapshot::default()),
            active_target: HostTarget::Local,
            active_surface: RemoteSurfaceKind::Chat,
            selected_remote_chat: None,
            pending_approval: None,
            approval_task: None,
        }
    }

    pub fn active_target(&self) -> &HostTarget {
        &self.active_target
    }

    pub fn active_surface(&self) -> RemoteSurfaceKind {
        self.active_surface
    }

    pub fn selected_remote_chat(&self) -> Option<&(DeviceId, ChatId)> {
        self.selected_remote_chat.as_ref()
    }

    pub fn pending_approval(&self) -> Option<&PendingPairingApproval> {
        self.pending_approval.as_ref()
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
                .and_then(|peer| peer.chats.first())
                .map(|chat| (host_id.clone(), chat.chat_id.clone()));
        }

        self.core.bump_and_notify(cx);

        true
    }

    pub fn set_active_surface(
        &mut self,
        surface: RemoteSurfaceKind,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.active_surface == surface {
            return false;
        }

        self.active_surface = surface;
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
            && self.active_surface == RemoteSurfaceKind::Chat
        {
            return false;
        }

        self.active_target = next_target;
        self.active_surface = RemoteSurfaceKind::Chat;
        self.selected_remote_chat = next_chat;
        self.core.bump_and_notify(cx);

        true
    }

    pub fn resolve_pairing_approval(&mut self, approved: bool, cx: &mut Context<Self>) {
        if let Some(mut pending) = self.pending_approval.take() {
            pending.resolve(approved);
            self.core.bump_and_notify(cx);
        }
    }

    pub fn start_watchers(&mut self, cx: &mut Context<Self>) {
        self.core.stop();
        self.approval_task = None;

        if let Some(manager) = self.runtime.remote_peers() {
            let initial = manager.snapshot();
            self.apply_snapshot(initial, cx);

            let rx = manager.subscribe();
            self.core.subscribe(rx, cx, |this, snapshot, cx| {
                this.apply_snapshot(snapshot, cx);
            });
        }

        if let Some(host) = self.runtime.remote_host() {
            let (tx, mut rx) = mpsc::channel::<PairingApprovalRequest>(4);
            host.set_pairing_approver(Some(tx));

            self.approval_task = Some(cx.spawn(async move |this, cx| {
                while let Some(req) = rx.recv().await {
                    let updated = this.update(cx, |store, cx| {
                        // Replace any stale prompt (dropping it cleanly rejects the old waiter).
                        store.pending_approval = Some(PendingPairingApproval::from_request(req));
                        store.core.bump_and_notify(cx);
                    });

                    if updated.is_err() {
                        break;
                    }
                }
            }));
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
