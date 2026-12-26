//! Shared GPUI scheduling and bridge helpers used across multiple `nmd_app` views.

use std::path::PathBuf;
use std::time::Duration;

use gpui::{App, AppContext, Context, SharedString, Task, WeakEntity};
use nmd_app_core::ChatSummary;
use nmd_base::id::{BackgroundTaskId, ChatId};
use nmd_base::path::normalize_local_path;
use nmd_chat::drivers::driver_for_kind;
use nmd_chat_ui::{ChatView, PreformattedInlineOutput, ProviderLogo};
use nmd_platform::path::to_native_path_buf;
use nmd_protocol::chat::BackgroundTask;
use nmd_protocol::provider::ProviderType;
use nmd_storage::provider::ProviderConfig;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

use crate::app_runtime::AppRuntime;

/// Result of awaiting and draining a batch of messages from a `tokio::sync::broadcast` receiver.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BroadcastBatch<T> {
    Items { items: Vec<T>, lagged: bool },
    Lagged,
    Closed,
}

/// Awaits the next broadcast message and drains any immediately queued messages (up to `max_batch`)
/// while preserving lag notifications encountered either on initial receive or mid-drain.
pub(crate) async fn recv_broadcast_batch<T: Clone>(
    rx: &mut broadcast::Receiver<T>,
    max_batch: Option<usize>,
) -> BroadcastBatch<T> {
    match rx.recv().await {
        Ok(first) => {
            let mut items = vec![first];
            let mut lagged = false;

            while max_batch.is_none_or(|limit| items.len() < limit) {
                match rx.try_recv() {
                    Ok(next) => items.push(next),
                    Err(TryRecvError::Empty | TryRecvError::Closed) => break,
                    Err(TryRecvError::Lagged(_)) => {
                        lagged = true;
                        break;
                    }
                }
            }

            BroadcastBatch::Items { items, lagged }
        }
        Err(RecvError::Lagged(_)) => BroadcastBatch::Lagged,
        Err(RecvError::Closed) => BroadcastBatch::Closed,
    }
}

/// Resolves a provider's icon logo from its configured icon key, falling back to the driver's
/// default icon key when `kind` is provided.
pub(crate) fn resolve_provider_logo(
    ty: Option<ProviderType>,
    icon_hint: Option<&str>,
) -> Option<ProviderLogo> {
    icon_hint.and_then(ProviderLogo::from_icon_key).or_else(|| {
        ty.and_then(|provider_type| {
            ProviderLogo::from_icon_key(driver_for_kind(provider_type).metadata().default_icon)
        })
    })
}

/// Resolves a [`ProviderConfig`]'s icon logo from its configured icon, display name, or driver default.
pub(crate) fn resolve_provider_config_logo(provider: &ProviderConfig) -> Option<ProviderLogo> {
    resolve_provider_logo(Some(provider.ty()), Some(provider.icon.as_str()))
        .or_else(|| resolve_provider_logo(Some(provider.ty()), Some(provider.name.as_str())))
}

/// Resolves a chat's provider logo from its configured provider entry, falling back to its provider type.
pub(crate) fn resolve_chat_provider_logo(
    chat: &ChatSummary,
    providers: &[ProviderConfig],
) -> Option<ProviderLogo> {
    providers
        .iter()
        .find(|p| p.id == chat.provider_id)
        .and_then(resolve_provider_config_logo)
        .or_else(|| resolve_provider_logo(Some(chat.provider_type), None))
}

/// Normalizes a local path or `file://` URI into a host-native `PathBuf`.
pub(crate) fn local_path_to_native_path_buf(raw: &str) -> PathBuf {
    to_native_path_buf(&normalize_local_path(raw))
}

/// Schedules a single-shot timer for `delay_ms` milliseconds to refresh relative-time buckets.
pub(crate) fn schedule_relative_time_refresh<T: 'static>(
    delay_ms: u64,
    cx: &mut Context<T>,
    on_fire: impl FnOnce(&mut T, &mut Context<T>) + 'static,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(delay_ms))
            .await;
        let _ = this.update(cx, on_fire);
    })
}

/// Fetches a background task's log output via `bridge` and delivers the combined text into `pane_weak`.
pub(crate) fn fetch_background_task_output_into_pane(
    bridge: &AppRuntime,
    chat_id: ChatId,
    task: BackgroundTask,
    pane_weak: WeakEntity<ChatView>,
    task_id: BackgroundTaskId,
    cx: &mut App,
) {
    bridge.read_background_task_output(chat_id, task, cx, move |snapshot, async_cx| {
        async_cx
            .spawn(async move |cx| {
                let output = cx
                    .background_spawn(async move {
                        let combined: String = snapshot
                            .chunks
                            .iter()
                            .map(|c| c.text.as_str())
                            .collect::<Vec<_>>()
                            .join("\n");

                        (!combined.trim().is_empty()).then(|| {
                            PreformattedInlineOutput::from_text(SharedString::from(combined))
                        })
                    })
                    .await;

                let _ = pane_weak.update(cx, |pane, cx| {
                    pane.set_background_task_output(task_id, output, cx);
                });
            })
            .detach();
    });
}

#[cfg(test)]
mod tests {
    use tokio::sync::broadcast;

    use super::{BroadcastBatch, recv_broadcast_batch};

    #[tokio::test]
    async fn recv_broadcast_batch_drains_respects_cap_reports_lag_and_handles_close() {
        let (tx, mut rx) = broadcast::channel::<u32>(8);

        for n in 1..=5 {
            tx.send(n).unwrap();
        }

        // Respects max_batch cap and preserves remaining items for the next call.
        assert_eq!(
            recv_broadcast_batch(&mut rx, Some(3)).await,
            BroadcastBatch::Items {
                items: vec![1, 2, 3],
                lagged: false,
            }
        );

        // Drains remaining queued items even if the sender closes right after sending.
        drop(tx);

        assert_eq!(
            recv_broadcast_batch(&mut rx, None).await,
            BroadcastBatch::Items {
                items: vec![4, 5],
                lagged: false,
            }
        );
        assert_eq!(
            recv_broadcast_batch(&mut rx, None).await,
            BroadcastBatch::Closed
        );

        // Initial Lagged when receiver falls behind before awaiting.
        let (tx2, mut rx2) = broadcast::channel::<u32>(2);

        for n in 1..=4 {
            tx2.send(n).unwrap();
        }

        assert_eq!(
            recv_broadcast_batch(&mut rx2, None).await,
            BroadcastBatch::Lagged
        );
        assert_eq!(
            recv_broadcast_batch(&mut rx2, None).await,
            BroadcastBatch::Items {
                items: vec![3, 4],
                lagged: false,
            }
        );
    }
}
