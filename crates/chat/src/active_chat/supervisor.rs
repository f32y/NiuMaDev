//! Single-owner Tokio supervisor actor managing one `ActiveChat`'s event pump, coalesced flush
//! timer, reactive settle timer, background work polling, external watermark follow-ups, turn task
//! ownership, and serialized SQLite checkpoints in a single `tokio::select!` loop.

use std::future::pending;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::Duration;

use nmd_base::id::ChatId;
use parking_lot::Mutex;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Sleep, sleep};

use super::status::SupervisorActivityFlags;
use super::{ActiveChat, BACKGROUND_WORK_POLL_INTERVAL_MS};
use crate::agent_client::{BoxFuture, ClientEvent};
use crate::external_sessions::{
    EXTERNAL_WATERMARK_FOLLOWUP_MS, EXTERNAL_WATERMARK_SECONDARY_FOLLOWUP_MS,
    refresh_chat_sync_watermark_if_changed,
};
use crate::time::now_ms;

pub(super) enum SupervisorCmd {
    AttachClientStream(mpsc::UnboundedReceiver<ClientEvent>),
    DrainEvents {
        reply: oneshot::Sender<()>,
    },
    CancelFlush,
    ScheduleReactiveSettle {
        epoch: u64,
        delay_ms: u64,
    },
    CancelReactiveSettle,
    EnsureBackgroundPoller,
    StartBackgroundPoller,
    CancelBackgroundPoller,
    ScheduleExternalWatermark {
        chat_id: ChatId,
    },
    CancelExternalWatermark,
    ScheduleCheckpoint {
        skip_if_closed: bool,
        schedule_followup: bool,
    },
    CheckpointNow {
        skip_if_closed: bool,
        schedule_followup: bool,
        reply: oneshot::Sender<()>,
    },
    AcquirePersistenceLease {
        reply: oneshot::Sender<oneshot::Sender<()>>,
    },
    RegisterTurnTask(JoinHandle<()>),
    StopActivities {
        reply: oneshot::Sender<()>,
    },
}

struct SupervisorPending {
    weak_chat: Weak<ActiveChat>,
    cmd_rx: mpsc::UnboundedReceiver<SupervisorCmd>,
}

/// One-time startup handoff storing the preferred Tokio handle and unspawned actor future when an
/// `ActiveChat` is constructed synchronously outside a Tokio runtime (such as `open_empty`).
pub(super) struct SupervisorBoot {
    handle: Option<TokioHandle>,
    pending: Option<SupervisorPending>,
}

impl SupervisorBoot {
    pub(super) fn new(handle: Option<TokioHandle>) -> Self {
        Self {
            handle,
            pending: None,
        }
    }

    pub(super) fn attach_or_spawn(
        boot: &Mutex<Self>,
        weak_chat: Weak<ActiveChat>,
        cmd_rx: mpsc::UnboundedReceiver<SupervisorCmd>,
    ) {
        let mut guard = boot.lock();
        let runtime = TokioHandle::try_current()
            .ok()
            .or_else(|| guard.handle.clone());

        if let Some(handle) = runtime {
            guard.handle = Some(handle.clone());
            drop(guard);
            handle.spawn(run_session_supervisor(weak_chat, cmd_rx));
        } else {
            guard.pending = Some(SupervisorPending { weak_chat, cmd_rx });
        }
    }

    pub(super) fn set_handle(boot: &Mutex<Self>, handle: TokioHandle) {
        let pending = {
            let mut guard = boot.lock();
            guard.handle = Some(handle.clone());
            guard.pending.take()
        };

        if let Some(SupervisorPending { weak_chat, cmd_rx }) = pending {
            handle.spawn(run_session_supervisor(weak_chat, cmd_rx));
        }
    }

    pub(super) fn ensure_started(boot: &Mutex<Self>) -> Option<TokioHandle> {
        let (handle, pending) = {
            let mut guard = boot.lock();
            let runtime = TokioHandle::try_current()
                .ok()
                .or_else(|| guard.handle.clone());

            if let Some(ref handle) = runtime {
                guard.handle = Some(handle.clone());
                (Some(handle.clone()), guard.pending.take())
            } else {
                (None, None)
            }
        };

        if let (Some(rt), Some(SupervisorPending { weak_chat, cmd_rx })) = (&handle, pending) {
            rt.spawn(run_session_supervisor(weak_chat, cmd_rx));
        }

        handle
    }
}

#[derive(Clone, Copy)]
enum WatermarkStage {
    Primary,
    Secondary,
    Tertiary,
}

struct WatermarkFollowup {
    chat_id: ChatId,
    stage: WatermarkStage,
    timer: Pin<Box<Sleep>>,
}

/// Mutable timer and background-activity state owned exclusively by `run_session_supervisor`.
pub(super) struct SupervisorLocal {
    client_rx: Option<mpsc::UnboundedReceiver<ClientEvent>>,
    flush_timer: Option<Pin<Box<Sleep>>>,
    reactive_settle_timer: Option<(u64, Pin<Box<Sleep>>)>,
    background_poll_timer: Option<Pin<Box<Sleep>>>,
    active_bg_poll: Option<BoxFuture<'static, ()>>,
    watermark_followup: Option<WatermarkFollowup>,
    turn_task: Option<JoinHandle<()>>,
    pending_bg_checkpoint: Option<(bool, bool)>,
    flags: Arc<SupervisorActivityFlags>,
}

impl SupervisorLocal {
    fn new(flags: Arc<SupervisorActivityFlags>) -> Self {
        Self {
            client_rx: None,
            flush_timer: None,
            reactive_settle_timer: None,
            background_poll_timer: None,
            active_bg_poll: None,
            watermark_followup: None,
            turn_task: None,
            pending_bg_checkpoint: None,
            flags,
        }
    }

    pub(super) fn schedule_flush(&mut self, delay_ms: u64) {
        if self.flush_timer.is_none() {
            self.flush_timer = Some(Box::pin(sleep(Duration::from_millis(delay_ms))));
        }
    }

    pub(super) fn cancel_flush(&mut self) {
        self.flush_timer = None;
    }

    pub(super) fn schedule_reactive_settle(&mut self, epoch: u64, delay_ms: u64) {
        self.reactive_settle_timer =
            Some((epoch, Box::pin(sleep(Duration::from_millis(delay_ms)))));
        self.flags
            .reactive_settle_armed
            .store(true, Ordering::Release);
    }

    pub(super) fn cancel_reactive_settle(&mut self) {
        self.reactive_settle_timer = None;
        self.flags
            .reactive_settle_armed
            .store(false, Ordering::Release);
    }

    pub(super) fn ensure_background_poller(&mut self) {
        if self.background_poll_timer.is_none() && self.active_bg_poll.is_none() {
            self.start_background_poller();
        }
    }

    pub(super) fn start_background_poller(&mut self) {
        self.active_bg_poll = None;
        self.background_poll_timer = Some(Box::pin(sleep(Duration::from_millis(
            BACKGROUND_WORK_POLL_INTERVAL_MS,
        ))));
    }

    pub(super) fn cancel_background_poller(&mut self) {
        self.background_poll_timer = None;
        self.active_bg_poll = None;
    }

    pub(super) fn schedule_external_watermark(&mut self, chat_id: ChatId) {
        self.watermark_followup = Some(WatermarkFollowup {
            chat_id,
            stage: WatermarkStage::Primary,
            timer: Box::pin(sleep(Duration::from_millis(EXTERNAL_WATERMARK_FOLLOWUP_MS))),
        });
    }

    pub(super) fn cancel_external_watermark(&mut self) {
        self.watermark_followup = None;
    }

    pub(super) fn register_turn_task(&mut self, handle: JoinHandle<()>) {
        self.turn_task = Some(handle);
    }

    fn queue_background_checkpoint(&mut self, skip_if_closed: bool, schedule_followup: bool) {
        self.pending_bg_checkpoint = Some(match self.pending_bg_checkpoint {
            Some((prev_skip, prev_followup)) => (
                prev_skip && skip_if_closed,
                prev_followup || schedule_followup,
            ),
            None => (skip_if_closed, schedule_followup),
        });
    }

    fn stop_all_activities(&mut self) {
        self.client_rx = None;
        self.flush_timer = None;
        self.cancel_reactive_settle();
        self.cancel_background_poller();
        self.watermark_followup = None;
        self.pending_bg_checkpoint = None;

        if let Some(handle) = self.turn_task.take() {
            handle.abort();
        }

        self.flags.turn_active.store(false, Ordering::Release);
    }
}

async fn run_session_supervisor(
    weak_chat: Weak<ActiveChat>,
    mut cmd_rx: mpsc::UnboundedReceiver<SupervisorCmd>,
) {
    let Some(flags) = weak_chat
        .upgrade()
        .map(|chat| Arc::clone(&chat.supervisor_flags))
    else {
        return;
    };

    let mut local = SupervisorLocal::new(flags);

    loop {
        if let Some((skip_if_closed, schedule_followup)) = local.pending_bg_checkpoint.take()
            && let Some(active) = weak_chat.upgrade()
        {
            active
                .execute_checkpoint_inline(skip_if_closed, schedule_followup, &mut local)
                .await;
            continue;
        }

        tokio::select! {
            biased;

            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    local.stop_all_activities();
                    break;
                };

                let Some(active) = weak_chat.upgrade() else {
                    local.stop_all_activities();
                    break;
                };

                handle_supervisor_cmd(&active, cmd, &mut local).await;
            }

            maybe_event = poll_client_rx(&mut local.client_rx), if local.client_rx.is_some() => {
                match maybe_event {
                    Some(event) => {
                        let Some(active) = weak_chat.upgrade() else {
                            local.stop_all_activities();
                            break;
                        };
                        active.handle_client_event(event, &mut local).await;
                    }
                    None => {
                        local.client_rx = None;
                    }
                }
            }

            _ = poll_optional_sleep(&mut local.flush_timer), if local.flush_timer.is_some() => {
                local.flush_timer = None;
                if let Some(active) = weak_chat.upgrade() {
                    active.flush_now_inner();
                }
            }

            _ = poll_reactive_settle(&mut local.reactive_settle_timer), if local.reactive_settle_timer.is_some() => {
                let Some((expected_epoch, _)) = local.reactive_settle_timer.take() else {
                    continue;
                };

                local
                    .flags
                    .reactive_settle_armed
                    .store(false, Ordering::Release);

                if let Some(active) = weak_chat.upgrade() {
                    active
                        .try_settle_reactive_turn(expected_epoch, &mut local)
                        .await;
                }
            }

            _ = poll_optional_future(&mut local.active_bg_poll), if local.active_bg_poll.is_some() => {
                local.active_bg_poll = None;

                if let Some(active) = weak_chat.upgrade()
                    && active.next_background_poll_target().is_some()
                {
                    local.background_poll_timer = Some(Box::pin(sleep(Duration::from_millis(
                        BACKGROUND_WORK_POLL_INTERVAL_MS,
                    ))));
                }
            }

            _ = poll_optional_sleep(&mut local.background_poll_timer), if local.background_poll_timer.is_some() => {
                local.background_poll_timer = None;

                if let Some(active) = weak_chat.upgrade()
                    && let Some((client, external_chat_id)) = active.next_background_poll_target()
                {
                    local.active_bg_poll = Some(Box::pin(async move {
                        client.poll_background_work(external_chat_id).await;
                    }));
                }
            }

            _ = poll_watermark(&mut local.watermark_followup), if local.watermark_followup.is_some() => {
                let Some(followup) = local.watermark_followup.take() else {
                    continue;
                };

                if let Some(active) = weak_chat.upgrade() {
                    advance_watermark_followup(&active, followup, &mut local).await;
                }
            }
        }
    }
}

async fn handle_supervisor_cmd(
    active: &Arc<ActiveChat>,
    cmd: SupervisorCmd,
    local: &mut SupervisorLocal,
) {
    match cmd {
        SupervisorCmd::AttachClientStream(rx) => {
            local.client_rx = Some(rx);
        }
        SupervisorCmd::DrainEvents { reply } => {
            while let Some(event) = local.client_rx.as_mut().and_then(|rx| rx.try_recv().ok()) {
                active.handle_client_event(event, local).await;
            }
            let _ = reply.send(());
        }
        SupervisorCmd::CancelFlush => {
            local.cancel_flush();
        }
        SupervisorCmd::ScheduleReactiveSettle { epoch, delay_ms } => {
            local.schedule_reactive_settle(epoch, delay_ms);
        }
        SupervisorCmd::CancelReactiveSettle => {
            local.cancel_reactive_settle();
        }
        SupervisorCmd::EnsureBackgroundPoller => {
            local.ensure_background_poller();
        }
        SupervisorCmd::StartBackgroundPoller => {
            local.start_background_poller();
        }
        SupervisorCmd::CancelBackgroundPoller => {
            local.cancel_background_poller();
        }
        SupervisorCmd::ScheduleExternalWatermark { chat_id } => {
            if active.is_external_sync_monitoring_enabled()
                && active
                    .external_sync
                    .allow_local_watermark_sync
                    .load(Ordering::Relaxed)
            {
                local.schedule_external_watermark(chat_id);
            } else {
                local.cancel_external_watermark();
            }
        }
        SupervisorCmd::CancelExternalWatermark => {
            local.cancel_external_watermark();
        }
        SupervisorCmd::ScheduleCheckpoint {
            skip_if_closed,
            schedule_followup,
        } => {
            local.queue_background_checkpoint(skip_if_closed, schedule_followup);
        }
        SupervisorCmd::CheckpointNow {
            skip_if_closed,
            schedule_followup,
            reply,
        } => {
            local.pending_bg_checkpoint = None;
            active
                .execute_checkpoint_inline(skip_if_closed, schedule_followup, local)
                .await;
            let _ = reply.send(());
        }
        SupervisorCmd::AcquirePersistenceLease { reply } => {
            if let Some((skip_if_closed, schedule_followup)) = local.pending_bg_checkpoint.take() {
                active
                    .execute_checkpoint_inline(skip_if_closed, schedule_followup, local)
                    .await;
            }

            let (release_tx, release_rx) = oneshot::channel();

            if reply.send(release_tx).is_ok() {
                let _ = release_rx.await;
            }
        }
        SupervisorCmd::RegisterTurnTask(handle) => {
            local.register_turn_task(handle);
        }
        SupervisorCmd::StopActivities { reply } => {
            local.stop_all_activities();
            let _ = reply.send(());
        }
    }
}

async fn advance_watermark_followup(
    active: &ActiveChat,
    followup: WatermarkFollowup,
    local: &mut SupervisorLocal,
) {
    if !active.is_external_sync_monitoring_enabled()
        || !active
            .external_sync
            .allow_local_watermark_sync
            .load(Ordering::Relaxed)
    {
        return;
    }

    let changed = refresh_chat_sync_watermark_if_changed(&active.db, &followup.chat_id, false)
        .await
        .unwrap_or(false);

    if changed {
        active
            .external_sync
            .last_local_activity_ms
            .store(now_ms(), Ordering::Relaxed);
    }

    let next_stage = match followup.stage {
        WatermarkStage::Primary => Some(WatermarkStage::Secondary),
        WatermarkStage::Secondary if changed => Some(WatermarkStage::Tertiary),
        WatermarkStage::Secondary | WatermarkStage::Tertiary => None,
    };

    if let Some(stage) = next_stage {
        local.watermark_followup = Some(WatermarkFollowup {
            chat_id: followup.chat_id,
            stage,
            timer: Box::pin(sleep(Duration::from_millis(
                EXTERNAL_WATERMARK_SECONDARY_FOLLOWUP_MS,
            ))),
        });
    }
}

async fn poll_client_rx(
    rx: &mut Option<mpsc::UnboundedReceiver<ClientEvent>>,
) -> Option<ClientEvent> {
    match rx.as_mut() {
        Some(receiver) => receiver.recv().await,
        None => pending().await,
    }
}

async fn poll_optional_sleep(timer: &mut Option<Pin<Box<Sleep>>>) {
    match timer.as_mut() {
        Some(sleep_fut) => sleep_fut.as_mut().await,
        None => pending().await,
    }
}

async fn poll_reactive_settle(timer: &mut Option<(u64, Pin<Box<Sleep>>)>) {
    match timer.as_mut() {
        Some((_, sleep_fut)) => sleep_fut.as_mut().await,
        None => pending().await,
    }
}

async fn poll_optional_future(fut: &mut Option<BoxFuture<'static, ()>>) {
    match fut.as_mut() {
        Some(active) => active.as_mut().await,
        None => pending().await,
    }
}

async fn poll_watermark(followup: &mut Option<WatermarkFollowup>) {
    match followup.as_mut() {
        Some(state) => state.timer.as_mut().await,
        None => pending().await,
    }
}
