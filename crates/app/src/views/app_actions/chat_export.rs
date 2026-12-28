//! Conversation Markdown copy and file export actions decoupled from shell chrome views.

use std::path::PathBuf;
use std::{env, fs};

use anyhow::{Context as _, Result};
use gpui::{App, AppContext, ClipboardItem, Entity, SharedString};
use nmd_base::id::ChatId;
use nmd_chat_ui::{ChatExportMetadata, format_chat_as_markdown, sanitize_export_filename};
use nmd_i18n::tr;
use nmd_platform::path::resolve_home_dir;
use nmd_ui::ToastTone;

use crate::app_runtime::{AppRuntime, now_ms};
use crate::app_state::AppState;
use crate::views::shell_overlays::{OverlayToastExt, ShellOverlayState};

fn prepare_chat_markdown_export_context(
    store: &Entity<AppState>,
    chat_id: &ChatId,
    cx: &App,
) -> Result<(AppRuntime, ChatExportMetadata, Option<String>)> {
    let store = store.read(cx);

    let chat = store
        .chats()
        .iter()
        .find(|entry| &entry.chat_id == chat_id)
        .cloned()
        .context("Conversation not found")?;
    let workspace = store.workspace_by_id(&chat.workspace_id);
    let provider_name = store
        .provider_by_id(&chat.provider_id)
        .map(|provider| provider.name.clone());

    let meta = ChatExportMetadata {
        title: chat.title.clone(),
        workspace_name: workspace.map(|ws| ws.name.clone()),
        cwd: (!chat.cwd.trim().is_empty()).then(|| chat.cwd.clone()),
        provider_name,
        exported_at_ms: now_ms(),
    };

    let workspace_root = workspace.map(|ws| ws.root_path.clone());
    Ok((store.runtime().clone(), meta, workspace_root))
}

/// Loads the full transcript for `chat_id`, formats it as Markdown off-thread, and copies it to
/// the clipboard with toast feedback.
pub(crate) fn copy_chat_markdown(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    chat_id: &ChatId,
    cx: &mut App,
) {
    let (bridge, meta, _) = match prepare_chat_markdown_export_context(store, chat_id, cx) {
        Ok(bundle) => bundle,
        Err(err) => {
            let title = tr!(cx, "chat.export_failed");
            overlays.toast_err(title, Some(SharedString::from(err.to_string())), cx);
            return;
        }
    };

    let load_fut = bridge.load_full_transcript(chat_id, cx);
    let overlays = overlays.downgrade();

    cx.spawn(async move |cx| match load_fut.await {
        Ok(items) => {
            let markdown = cx
                .background_spawn(async move { format_chat_as_markdown(&meta, &items) })
                .await;
            cx.update(|cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(markdown));
            });
            let _ = overlays.update(cx, |overlays, cx| {
                let title = tr!(cx, "chat.copied_markdown_toast");
                overlays.push_toast(ToastTone::Success, title, None, cx);
            });
        }
        Err(err) => {
            let _ = overlays.update(cx, |overlays, cx| {
                overlays.push_toast(
                    ToastTone::Error,
                    tr!(cx, "chat.export_failed"),
                    Some(SharedString::from(err.to_string())),
                    cx,
                );
            });
        }
    })
    .detach();
}

/// Loads the full transcript for `chat_id`, prompts for a save path, and writes Markdown off-thread.
pub(crate) fn export_chat_markdown(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    chat_id: &ChatId,
    cx: &mut App,
) {
    let (bridge, meta, workspace_root) =
        match prepare_chat_markdown_export_context(store, chat_id, cx) {
            Ok(bundle) => bundle,
            Err(err) => {
                let title = tr!(cx, "chat.export_failed");
                overlays.toast_err(title, Some(SharedString::from(err.to_string())), cx);
                return;
            }
        };

    let suggested_name = sanitize_export_filename(&meta.title);
    let load_fut = bridge.load_full_transcript(chat_id, cx);
    let overlays = overlays.downgrade();

    cx.spawn(async move |cx| {
        let items = match load_fut.await {
            Ok(items) => items,
            Err(err) => {
                let _ = overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        tr!(cx, "chat.export_failed"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                });

                return;
            }
        };

        let (markdown, default_dir) = cx
            .background_spawn(async move {
                let default_dir =
                    resolve_export_directory(workspace_root.as_deref(), meta.cwd.as_deref());
                let markdown = format_chat_as_markdown(&meta, &items);
                (markdown, default_dir)
            })
            .await;
        let path_rx = cx.update(|cx| cx.prompt_for_new_path(&default_dir, Some(&suggested_name)));

        let Ok(prompt_result) = path_rx.await else {
            return;
        };

        let target_path = match prompt_result {
            Ok(Some(path)) => path,
            Ok(None) => return,
            Err(err) => {
                let _ = overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        tr!(cx, "chat.export_failed"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                });

                return;
            }
        };

        let write_path = target_path.clone();
        let write_result = cx
            .background_spawn(async move { fs::write(&write_path, markdown) })
            .await;

        match write_result {
            Ok(()) => {
                let filename = target_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(&suggested_name)
                    .to_string();

                let _ = overlays.update(cx, |overlays, cx| {
                    let title = tr!(cx, "chat.exported_markdown_toast", filename = filename);
                    overlays.push_toast(ToastTone::Success, title, None, cx);
                });
            }
            Err(err) => {
                let _ = overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        tr!(cx, "chat.export_failed"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                });
            }
        }
    })
    .detach();
}

fn resolve_export_directory(workspace_root: Option<&str>, cwd: Option<&str>) -> PathBuf {
    for candidate in [workspace_root, cwd].into_iter().flatten() {
        let path = PathBuf::from(candidate);
        if path.is_dir() {
            return path;
        }
    }

    if let Some(home) = resolve_home_dir() {
        let desktop = home.join("Desktop");

        if desktop.is_dir() {
            return desktop;
        }
        if home.is_dir() {
            return home;
        }
    }

    env::temp_dir()
}
