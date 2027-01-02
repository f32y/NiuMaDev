//! General view, dialog, clipboard, path-picker, and provider-probe helpers shared across
//! application views without coupling non-settings surfaces to `settings_helpers`.

use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    App, AsyncApp, ClipboardItem, Context, Entity, FileDialogFilter, PathPromptOptions,
    SharedString, Subscription, Task, WeakEntity,
};
use gpui_tokio::Tokio;
use nmd_base::id::{BotId, ChatId, DeviceId, ProviderId, WorkspaceId};
use nmd_i18n::{UiLocale, translate_in_app};
use nmd_protocol::provider::{ModelDiscoverySource, ProviderStatus};
use nmd_remote::HostConnectionState;
use nmd_remote_core::protocol::{RemoteCommand, RemoteConnectionPath, RemoteDevicePlatform};
use nmd_ui::{TextInputView, Theme, ToastTone, UiTone};

use crate::app_state::{ActiveSurface, AppState, ProviderModelNotice};
use crate::views::shell_overlays::{OverlayToastExt, ShellOverlayState};

/// Subscribes an always-visible view to `Theme` and `UiLocale` updates.
pub(crate) fn observe_theme_locale<V: 'static>(cx: &mut Context<V>) -> [Subscription; 2] {
    [
        cx.observe_global::<Theme>(|_this, cx| cx.notify()),
        cx.observe_global::<UiLocale>(|_this, cx| cx.notify()),
    ]
}

/// Subscribes a view with an explicit `active` flag to `Theme` and `UiLocale` changes.
pub(crate) fn observe_active_theme_locale<V: 'static>(
    cx: &mut Context<V>,
    is_active: fn(&V) -> bool,
) -> [Subscription; 2] {
    observe_active_theme_locale_with(cx, is_active, |_this, cx| cx.notify())
}

pub(crate) fn observe_active_theme_locale_with<V: 'static>(
    cx: &mut Context<V>,
    is_active: fn(&V) -> bool,
    on_locale: fn(&mut V, &mut Context<V>),
) -> [Subscription; 2] {
    let theme_sub = cx.observe_global::<Theme>(move |this, cx| {
        if is_active(this) {
            cx.notify();
        }
    });

    let locale_sub = cx.observe_global::<UiLocale>(move |this, cx| {
        if is_active(this) {
            on_locale(this, cx);
        }
    });

    [theme_sub, locale_sub]
}

/// Opens a single-item file or directory dialog and invokes `on_pick` on the foreground executor
/// only if the user chose a path.
pub(super) fn pick_single_path<V: 'static>(
    files: bool,
    directories: bool,
    prompt: SharedString,
    file_types: Vec<FileDialogFilter>,
    cx: &mut Context<V>,
    on_pick: impl FnOnce(WeakEntity<V>, PathBuf, &mut AsyncApp) + 'static,
) {
    let receiver = cx.prompt_for_paths(PathPromptOptions {
        files,
        directories,
        multiple: false,
        prompt: Some(prompt),
        file_types,
    });

    cx.spawn(async move |this, cx| {
        if let Ok(Ok(Some(paths))) = receiver.await
            && let Some(path) = paths.into_iter().next()
        {
            on_pick(this, path, cx);
        }
    })
    .detach();
}

/// Prompts for a single file (`files = true`) or directory (`files = false`) and writes it to `input`.
pub(super) fn pick_path_into_input<V: 'static>(
    input: Option<Entity<TextInputView>>,
    files: bool,
    prompt: SharedString,
    cx: &mut Context<V>,
) {
    let Some(input) = input else {
        return;
    };

    pick_single_path(
        files,
        !files,
        prompt,
        Vec::new(),
        cx,
        move |_this, path, cx| {
            let text = path.to_string_lossy().into_owned();
            input.update(cx, |input, cx| input.set_value(text, cx));
        },
    );
}

/// Silently refreshes a provider's discovered model catalog and updates `AppState` in place.
pub(super) fn refresh_provider_models_silently(
    store: &Entity<AppState>,
    provider_id: ProviderId,
    cx: &mut App,
) {
    let bridge = store.read(cx).runtime().clone();
    let store_ref = store.clone();
    let target_id = provider_id.clone();
    let req_epoch = store.update(cx, |store, cx| {
        store.begin_provider_models_refresh(provider_id.clone(), false, cx)
    });

    bridge.bridge_ready_runtime(
        cx,
        "Model discovery failed",
        || Err("Runtime is still starting".to_string()),
        move |rt| async move { rt.refresh_provider_models(&provider_id).await },
        move |outcome, async_cx| {
            store_ref.update(async_cx, |store, cx| {
                if !store.is_provider_models_refresh_current(&target_id, req_epoch, cx) {
                    return;
                }

                match outcome {
                    Ok(result) if result.stale => {
                        store.set_provider_models_refreshing(target_id.clone(), false, cx);
                    }
                    Ok(result) => {
                        let notice = (result.source == ModelDiscoverySource::HarnessCliFallback)
                            .then(|| {
                                ProviderModelNotice::FallbackWarning(
                                    result.endpoint_error.unwrap_or_else(|| {
                                        "Unsupported model list endpoint".to_string()
                                    }),
                                )
                            });

                        store.complete_provider_models_refresh(
                            target_id.clone(),
                            Some(result.models),
                            notice,
                            cx,
                        );
                    }
                    Err(_) => {
                        store.set_provider_models_refreshing(target_id.clone(), false, cx);
                    }
                }
            });
        },
    );
}

/// Probes a provider's local installation/auth status and optionally warms its empty model cache
/// once the probe reports `ProviderStatus::Ready`.
pub(super) fn probe_provider_and_warm_models(
    store: &Entity<AppState>,
    provider_id: ProviderId,
    warm_if_ready: bool,
    cx: &mut App,
) {
    let bridge = store.read(cx).runtime().clone();
    let store_ref = store.clone();

    bridge.probe_provider(provider_id, cx, move |snapshot, async_cx| {
        let Some(snap) = snapshot else {
            return;
        };

        let ready_id = (warm_if_ready && snap.installed && snap.status == ProviderStatus::Ready)
            .then(|| snap.provider_id.clone());
        store_ref.update(async_cx, |store, cx| {
            store.apply_provider_status(snap, cx);
        });

        let Some(ready_id) = ready_id else {
            return;
        };

        let should_refresh = store_ref.read_with(async_cx, |store, app| {
            store.runtime_ready()
                && store.provider_models(&ready_id).is_empty()
                && !store.is_provider_models_refreshing(&ready_id, app)
        });

        if should_refresh {
            async_cx.update(|cx| {
                refresh_provider_models_silently(&store_ref, ready_id, cx);
            });
        }
    });
}

/// Writes `text` to the system clipboard and pushes a success toast with `toast_title`.
pub(super) fn copy_to_clipboard_toast(
    overlays: &Entity<ShellOverlayState>,
    text: impl Into<String>,
    toast_title: impl Into<SharedString>,
    cx: &mut App,
) {
    cx.write_to_clipboard(ClipboardItem::new_string(text.into()));
    overlays.toast_ok(toast_title, None, cx);
}

/// Returns the active workspace ID, falling back to the first configured workspace.
pub(super) fn default_workspace_id(store: &AppState) -> Option<WorkspaceId> {
    store
        .active_workspace_id()
        .cloned()
        .or_else(|| store.workspaces().first().map(|ws| ws.id.clone()))
}

/// Navigates to Provider settings targeting `provider_id` (or the first configured provider).
pub(super) fn open_provider_settings_or_first(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    provider_id: Option<ProviderId>,
    cx: &mut App,
) {
    let target_id =
        provider_id.or_else(|| store.read(cx).providers().first().map(|p| p.id.clone()));

    if let Some(pid) = target_id {
        overlays.update(cx, |overlays, cx| {
            overlays.open_provider_settings(pid, cx);
        });
    }
}

/// Spawns a periodic timer task that runs `on_tick` until the view is dropped or `on_tick` returns
/// `false`. Drop the returned `Task` on deactivation to stop polling immediately.
pub(super) fn spawn_active_interval_poll<V: 'static>(
    interval: Duration,
    cx: &mut Context<V>,
    mut on_tick: impl FnMut(&mut V, &mut Context<V>) -> bool + 'static,
) -> Task<()> {
    cx.spawn(async move |weak, cx| {
        loop {
            cx.background_executor().timer(interval).await;

            let keep_going = weak
                .update(cx, |this, cx| on_tick(this, cx))
                .unwrap_or(false);

            if !keep_going {
                break;
            }
        }
    })
}

/// Selects an already-open chat or reopens a historical chat, dismissing modal dialogs afterward.
pub(super) fn open_or_reopen_chat_and_dismiss<V: 'static>(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    chat_id: &ChatId,
    is_open: bool,
    error_title_key: &'static str,
    cx: &mut Context<V>,
) {
    if is_open {
        store.update(cx, |store, cx| {
            store.select_chat(chat_id, cx);
        });
        overlays.update(cx, |overlays, cx| {
            overlays.dismiss_dialogs(cx);
        });

        return;
    }

    reopen_chat_and_dismiss(store, overlays, chat_id, None, None, error_title_key, cx);
}

/// Reopens a historical chat (optionally replacing an empty source tab), dismisses active modal
/// dialogs on success, and emits an optional success or error toast.
pub(super) fn reopen_chat_and_dismiss<V: 'static>(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    chat_id: &ChatId,
    replace_chat_id: Option<&ChatId>,
    success_toast_key: Option<&'static str>,
    error_title_key: &'static str,
    cx: &mut Context<V>,
) {
    let task = store.update(cx, |store, cx| match replace_chat_id {
        Some(replace_id) => {
            store.reopen_chat_from_history_replacing_empty(chat_id, Some(replace_id), cx)
        }
        None => store.reopen_chat_from_history(chat_id, cx),
    });

    let overlays = overlays.clone();

    cx.spawn(async move |_this, cx| {
        let result = task.await;

        cx.update(|cx| match result {
            Ok(_) => {
                overlays.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);

                    if let Some(toast_key) = success_toast_key {
                        let msg = translate_in_app(cx, toast_key);
                        overlays.push_toast(ToastTone::Success, msg, None, cx);
                    }
                });
            }
            Err(err) => {
                let title = translate_in_app(cx, error_title_key);
                overlays.toast_err(title, Some(SharedString::from(err.to_string())), cx);
            }
        });
    })
    .detach();
}

/// Checks whether `raw.trim()` matches `cached_lower` ASCII case-insensitively without allocating.
pub(super) fn eq_trimmed_ascii_lower(raw: &str, cached_lower: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.len() == cached_lower.len()
        && trimmed
            .bytes()
            .zip(cached_lower.bytes())
            .all(|(lhs, rhs)| lhs.to_ascii_lowercase() == rhs)
}

/// Formats a byte count using integer bytes, integer KB, and one-decimal MB.
///
/// Unlike `nmd_base::format::format_byte_size` (which formats KB with one decimal place and
/// scales up to GB), settings progress bars and session badges keep whole-number KB to reduce
/// width jitter on live download rates and compact metadata rows.
pub(super) fn format_compact_byte_size(bytes: f64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;

    if !bytes.is_finite() || bytes <= 0.0 {
        return "0 B".to_string();
    }

    if bytes >= MIB {
        format!("{:.1} MB", bytes / MIB)
    } else if bytes >= KIB {
        format!("{:.0} KB", bytes / KIB)
    } else {
        format!("{bytes:.0} B")
    }
}

/// Returns the user-facing display label for a remote device platform.
pub(crate) const fn remote_platform_label(platform: RemoteDevicePlatform) -> &'static str {
    match platform {
        RemoteDevicePlatform::Ios => "iOS",
        RemoteDevicePlatform::Ipados => "iPadOS",
        RemoteDevicePlatform::Macos => "macOS",
        RemoteDevicePlatform::Windows => "Windows",
        RemoteDevicePlatform::Linux => "Linux",
        RemoteDevicePlatform::Web => "Web",
        RemoteDevicePlatform::Other => "Device",
    }
}

/// Maps a remote peer's [`HostConnectionState`] to a consistent badge label and semantic tone.
pub(crate) const fn remote_peer_connection_badge(
    state: &HostConnectionState,
) -> (&'static str, UiTone) {
    match state {
        HostConnectionState::Online {
            path: RemoteConnectionPath::Lan,
        } => ("LAN", UiTone::Ok),
        HostConnectionState::Online {
            path: RemoteConnectionPath::Relay,
        } => ("Relay", UiTone::Accent),
        HostConnectionState::Online { .. } => ("Online", UiTone::Ok),
        HostConnectionState::Connecting | HostConnectionState::Reconnecting => {
            ("Connecting", UiTone::Warn)
        }
        HostConnectionState::Refused => ("Revoked", UiTone::Danger),
        HostConnectionState::VersionMismatch { .. } => ("Version Mismatch", UiTone::Danger),
        HostConnectionState::Unreachable { .. } => ("Unreachable", UiTone::Warn),
        HostConnectionState::Offline | HostConnectionState::Disconnected => {
            ("Offline", UiTone::Neutral)
        }
    }
}

/// Dispatches a fire-and-forget remote RPC on Tokio and reports any transport/RPC error as a toast.
pub(crate) fn spawn_remote_command_with_toast(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    host_id: DeviceId,
    command: RemoteCommand,
    cx: &mut App,
) {
    let Some(manager) = store.read(cx).runtime().remote_peers() else {
        return;
    };

    let overlays = overlays.clone();
    let task = Tokio::spawn(cx, async move { manager.request(host_id, command).await });

    cx.spawn(async move |cx| {
        let err_msg = match task.await {
            Ok(Ok(_)) => None,
            Ok(Err(err)) => Some(err.to_string()),
            Err(err) => Some(err.to_string()),
        };

        if let Some(err) = err_msg {
            overlays.toast_err_async(err, None, cx);
        }
    })
    .detach();
}

/// Opens (or lazily creates) a remote Bot's home chat, selects it on the remote peer store,
/// switches to the workspace surface, and optionally opens the right-side Bot panel.
pub(crate) fn open_remote_bot_home_chat(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    host_id: DeviceId,
    bot_id: BotId,
    open_panel: bool,
    cx: &mut App,
) {
    let Some(manager) = store.read(cx).runtime().remote_peers() else {
        return;
    };

    let store_ref = store.clone();
    let remote_peers = store.read(cx).remote_peers_store().clone();
    let overlays_ref = overlays.clone();
    let rpc_host_id = host_id.clone();
    let rpc_bot_id = bot_id.clone();

    let task = Tokio::spawn(cx, async move {
        manager.open_bot_home_chat(rpc_host_id, rpc_bot_id).await
    });

    cx.spawn(async move |cx| match task.await {
        Ok(Ok(chat)) => {
            let title = chat.display_title().to_string();

            cx.update(|cx| {
                remote_peers.update(cx, |rp, cx| {
                    rp.select_remote_bot_chat(
                        host_id,
                        bot_id,
                        chat.chat_id,
                        Some(title),
                        open_panel,
                        cx,
                    );
                });

                store_ref.update(cx, |store, cx| {
                    store.set_surface(ActiveSurface::Workspace, cx);
                });
            });
        }
        Ok(Err(err)) => {
            overlays_ref.toast_err_async(err.to_string(), None, cx);
        }
        Err(err) => {
            overlays_ref.toast_err_async(err.to_string(), None, cx);
        }
    })
    .detach();
}
