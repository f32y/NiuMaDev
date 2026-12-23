//! Shared GPUI scheduling and bridge helpers used across multiple `nmd_app` views.

use std::path::PathBuf;
use std::time::Duration;

use gpui::{App, Context, SharedString, Task, WeakEntity};
use nmd_base::id::{BackgroundTaskId, ChatId};
use nmd_base::path::normalize_local_path;
use nmd_chat::drivers::driver_for_kind;
use nmd_chat_ui::{ChatView, PreformattedInlineOutput, ProviderLogo};
use nmd_platform::path::to_native_path_buf;
use nmd_protocol::chat::BackgroundTask;
use nmd_protocol::provider::ProviderKind;

use crate::app_runtime::AppRuntime;

/// Resolves a provider's icon logo from its configured icon key, falling back to the driver's
/// default icon key when `kind` is provided.
pub(crate) fn resolve_provider_logo(
    kind: Option<ProviderKind>,
    icon_hint: Option<&str>,
) -> Option<ProviderLogo> {
    icon_hint.and_then(ProviderLogo::from_icon_key).or_else(|| {
        kind.and_then(|provider_kind| {
            ProviderLogo::from_icon_key(driver_for_kind(provider_kind).metadata().default_icon)
        })
    })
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
                    .background_executor()
                    .spawn(async move {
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
