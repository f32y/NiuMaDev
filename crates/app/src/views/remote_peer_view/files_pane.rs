//! Remote workspace file browser, UTF-8 text preview, and multiplexed streaming upload/download
//! surface for [`RemotePeerView`].

use std::path::{Path, PathBuf};

use gpui::{
    AppContext, Context, Entity, ExternalPaths, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Task, div, px,
};
use gpui_tokio::Tokio;
use nmd_base::format::format_byte_size;
use nmd_base::id::{DeviceId, WorkspaceId};
use nmd_remote::RemoteTransportError;
use nmd_remote_core::protocol::{
    RemoteCommand, RemoteFsEntryKind, RemoteFsListPayload, RemoteFsReadTextPayload,
};
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Divider, Icon, IconName, StyledExt, TextInputView,
    UiSize, UiTone, h_between_gap, h_stack, h_wrap, text_el, trunc_text, v_flex, v_stack,
};

use crate::app_runtime::DesktopRemotePeerEntry;
use crate::views::remote_peer_view::RemotePeerView;
use crate::views::shell_overlays::OverlayToastExt;
use crate::views::view_helpers::{copy_to_clipboard_toast, pick_single_path};

pub(super) struct RemoteFilesState {
    pub(super) workspace_id: Option<WorkspaceId>,
    pub(super) current_dir: String,
    pub(super) listing: Option<RemoteFsListPayload>,
    pub(super) loading_dir: bool,
    pub(super) preview: Option<RemoteFsReadTextPayload>,
    pub(super) preview_text: SharedString,
    pub(super) loading_file: bool,
    pub(super) transfer_busy: bool,
    pub(super) mkdir_input: Entity<TextInputView>,
    pub(super) dir_task: Option<Task<()>>,
    pub(super) file_task: Option<Task<()>>,
}

impl RemoteFilesState {
    pub(super) fn new(cx: &mut Context<RemotePeerView>) -> Self {
        let mkdir_input = cx.new(|cx| TextInputView::with_rounded("New folder name", "", cx));

        Self {
            workspace_id: None,
            current_dir: String::new(),
            listing: None,
            loading_dir: false,
            preview: None,
            preview_text: SharedString::default(),
            loading_file: false,
            transfer_busy: false,
            mkdir_input,
            dir_task: None,
            file_task: None,
        }
    }

    pub(super) fn cancel_tasks(&mut self) {
        self.dir_task = None;
        self.file_task = None;
        self.loading_dir = false;
        self.loading_file = false;
    }

    pub(super) fn reset_for_host(&mut self) {
        self.cancel_tasks();
        self.workspace_id = None;
        self.current_dir.clear();
        self.listing = None;
        self.preview = None;
        self.preview_text = SharedString::default();
    }
}

impl RemotePeerView {
    pub(super) fn ensure_files_loaded(
        &mut self,
        peer: &DesktopRemotePeerEntry,
        cx: &mut Context<Self>,
    ) {
        let desired_ws = self
            .files
            .workspace_id
            .as_ref()
            .filter(|id| peer.workspaces.iter().any(|ws| &ws.id == *id))
            .cloned()
            .or_else(|| peer.workspaces.first().map(|ws| ws.id.clone()));

        if desired_ws != self.files.workspace_id {
            self.files.workspace_id = desired_ws.clone();
            self.files.current_dir.clear();
            self.files.listing = None;
            self.files.preview = None;
            self.files.preview_text = SharedString::default();
        }

        if let Some(ws_id) = desired_ws
            && self.files.listing.is_none()
            && !self.files.loading_dir
        {
            self.load_remote_dir(peer.host_id.clone(), ws_id, String::new(), cx);
        }
    }

    pub(super) fn load_remote_dir(
        &mut self,
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        relative_path: String,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        self.files.workspace_id = Some(workspace_id.clone());
        self.files.current_dir = relative_path.clone();
        self.files.loading_dir = true;

        let expected_ws = workspace_id.clone();
        let expected_dir = relative_path.clone();
        let rel_opt = (!relative_path.is_empty()).then_some(relative_path);

        let task = Tokio::spawn(cx, async move {
            let val = manager
                .request(
                    host_id,
                    RemoteCommand::FsListDir {
                        workspace_id,
                        relative_path: rel_opt,
                        show_hidden: Some(false),
                    },
                )
                .await?;

            serde_json::from_value::<RemoteFsListPayload>(val)
                .map_err(|err| RemoteTransportError::Core(err.into()))
        });

        self.files.dir_task = Some(cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| {
                if this.files.workspace_id.as_ref() != Some(&expected_ws)
                    || this.files.current_dir != expected_dir
                {
                    return;
                }

                this.files.loading_dir = false;
                this.files.dir_task = None;

                match res {
                    Ok(Ok(listing)) => this.files.listing = Some(listing),
                    Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                    Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
                }

                cx.notify();
            });
        }));
    }

    fn load_remote_text_file(
        &mut self,
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        relative_path: String,
        cx: &mut Context<Self>,
    ) {
        if self
            .files
            .preview
            .as_ref()
            .is_some_and(|p| p.relative_path == relative_path)
            && !self.files.loading_file
        {
            return;
        }

        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        self.files.loading_file = true;
        cx.notify();

        let expected_path = relative_path.clone();

        let task = Tokio::spawn(cx, async move {
            let val = manager
                .request(
                    host_id,
                    RemoteCommand::FsReadText {
                        workspace_id,
                        relative_path,
                        max_bytes: None,
                    },
                )
                .await?;

            serde_json::from_value::<RemoteFsReadTextPayload>(val)
                .map_err(|err| RemoteTransportError::Core(err.into()))
        });

        self.files.file_task = Some(cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| {
                this.files.loading_file = false;
                this.files.file_task = None;

                match res {
                    Ok(Ok(payload)) if payload.relative_path == expected_path => {
                        this.files.preview_text = SharedString::from(payload.text.clone());
                        this.files.preview = Some(payload);
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                    Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
                }

                cx.notify();
            });
        }));
    }

    fn create_remote_folder(
        &mut self,
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        cx: &mut Context<Self>,
    ) {
        let name = self.files.mkdir_input.read(cx).text().trim().to_string();

        if name.is_empty() {
            return;
        }

        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        let target_rel = join_remote_rel(&self.files.current_dir, &name);
        let reload_host = host_id.clone();
        let reload_ws = workspace_id.clone();
        let reload_dir = self.files.current_dir.clone();

        self.files
            .mkdir_input
            .update(cx, |input, cx| input.set_value("", cx));

        let task = Tokio::spawn(cx, async move {
            manager
                .request(
                    host_id,
                    RemoteCommand::FsMkdir {
                        workspace_id,
                        relative_path: target_rel,
                    },
                )
                .await
        });

        cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| match res {
                Ok(Ok(_)) => this.load_remote_dir(reload_host, reload_ws, reload_dir, cx),
                Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
            });
        })
        .detach();
    }

    fn delete_remote_entry(
        &mut self,
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        relative_path: String,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        let reload_host = host_id.clone();
        let reload_ws = workspace_id.clone();
        let reload_dir = self.files.current_dir.clone();
        let deleted_path = relative_path.clone();

        let task = Tokio::spawn(cx, async move {
            manager
                .request(
                    host_id,
                    RemoteCommand::FsDelete {
                        workspace_id,
                        relative_path,
                        permanent: Some(false),
                    },
                )
                .await
        });

        cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| match res {
                Ok(Ok(_)) => {
                    if this
                        .files
                        .preview
                        .as_ref()
                        .is_some_and(|p| p.relative_path == deleted_path)
                    {
                        this.files.preview = None;
                        this.files.preview_text = SharedString::default();
                    }

                    this.load_remote_dir(reload_host, reload_ws, reload_dir, cx);
                }
                Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
            });
        })
        .detach();
    }

    fn upload_local_file_dialog(
        &mut self,
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        cx: &mut Context<Self>,
    ) {
        pick_single_path(
            true,
            false,
            SharedString::new_static("Choose a local file to upload to the remote workspace"),
            Vec::new(),
            cx,
            move |weak, local_path, async_cx| {
                let _ = weak.update(async_cx, |this, cx| {
                    this.upload_local_paths(host_id, workspace_id, vec![local_path], cx);
                });
            },
        );
    }

    fn upload_local_paths(
        &mut self,
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if self.files.transfer_busy || paths.is_empty() {
            return;
        }

        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        let target_dir = self.files.current_dir.clone();
        let reload_host = host_id.clone();
        let reload_ws = workspace_id.clone();
        let reload_dir = target_dir.clone();

        self.files.transfer_busy = true;
        cx.notify();

        let task = Tokio::spawn(cx, async move {
            let mut uploaded = 0usize;
            let mut total_bytes = 0u64;

            for local_path in paths {
                let Some(file_name) = local_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| !name.is_empty())
                else {
                    continue;
                };

                let remote_rel = join_remote_rel(&target_dir, file_name);

                let summary = manager
                    .upload_workspace_file(
                        host_id.clone(),
                        workspace_id.clone(),
                        remote_rel,
                        local_path,
                    )
                    .await?;

                uploaded += 1;
                total_bytes = total_bytes.saturating_add(summary.byte_length);
            }

            Ok::<_, RemoteTransportError>((uploaded, total_bytes))
        });

        cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| {
                this.files.transfer_busy = false;

                match res {
                    Ok(Ok((count, bytes))) => {
                        this.overlays.toast_ok(
                            format!("Uploaded {count} file(s) ({})", format_byte_size(bytes)),
                            None,
                            cx,
                        );

                        this.load_remote_dir(reload_host, reload_ws, reload_dir, cx);
                    }
                    Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                    Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
                }

                cx.notify();
            });
        })
        .detach();
    }

    fn download_remote_file_dialog(
        &mut self,
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        relative_path: String,
        cx: &mut Context<Self>,
    ) {
        if self.files.transfer_busy {
            return;
        }

        let suggested_name = Path::new(&relative_path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("download.bin")
            .to_string();

        let default_dir = PathBuf::from(".");
        let path_rx = cx.prompt_for_new_path(&default_dir, Some(&suggested_name));

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(dest_path))) = path_rx.await else {
                return;
            };

            let _ = this.update(cx, |this, cx| {
                let Some(manager) = this.store.read(cx).runtime().remote_peers() else {
                    return;
                };

                this.files.transfer_busy = true;
                cx.notify();

                let task = Tokio::spawn(cx, async move {
                    manager
                        .download_workspace_file(host_id, workspace_id, relative_path, dest_path)
                        .await
                });

                cx.spawn(async move |this, cx| {
                    let res = task.await;

                    let _ = this.update(cx, |this, cx| {
                        this.files.transfer_busy = false;

                        match res {
                            Ok(Ok(summary)) => {
                                this.overlays.toast_ok(
                                    format!(
                                        "Downloaded {} ({})",
                                        summary.relative_path,
                                        format_byte_size(summary.byte_length)
                                    ),
                                    None,
                                    cx,
                                );
                            }
                            Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                            Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
                        }

                        cx.notify();
                    });
                })
                .detach();
            });
        })
        .detach();
    }

    pub(super) fn render_files_surface(
        &self,
        peer: &DesktopRemotePeerEntry,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let hover_bg = theme.sidebar_hover;

        let active_ws_id = self
            .files
            .workspace_id
            .clone()
            .or_else(|| peer.workspaces.first().map(|ws| ws.id.clone()));

        let mut ws_bar = h_wrap(6.0);

        for ws in &peer.workspaces {
            let selected = active_ws_id.as_ref() == Some(&ws.id);
            let host_id = peer.host_id.clone();
            let ws_id = ws.id.clone();

            let label = if let Some(branch) = &ws.git_branch {
                format!("{} ({branch})", ws.name)
            } else {
                ws.name.clone()
            };

            let btn = Button::new(
                SharedString::from(format!("remote-files-ws-{}", ws.id.as_str())),
                label,
            )
            .size(UiSize::Xs)
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                if this.files.workspace_id.as_ref() == Some(&ws_id) {
                    return;
                }

                this.files.preview = None;
                this.files.preview_text = SharedString::default();
                this.load_remote_dir(host_id.clone(), ws_id.clone(), String::new(), cx);
                cx.notify();
            }));

            ws_bar = ws_bar.child(if selected {
                btn.primary()
            } else {
                btn.secondary()
            });
        }

        let Some(ws_id) = active_ws_id else {
            return v_flex()
                .flex_1()
                .size_full()
                .items_center()
                .justify_center()
                .child(text_el(
                    13.0,
                    theme.fg_muted,
                    "No workspaces available on this remote computer.",
                ))
                .into_any_element();
        };

        let parent_dir = parent_remote_rel(&self.files.current_dir);
        let host_up = peer.host_id.clone();
        let ws_up = ws_id.clone();
        let host_refresh = peer.host_id.clone();
        let ws_refresh = ws_id.clone();
        let cur_dir_refresh = self.files.current_dir.clone();
        let host_upload = peer.host_id.clone();
        let ws_upload = ws_id.clone();
        let host_mkdir = peer.host_id.clone();
        let ws_mkdir = ws_id.clone();
        let host_drop = peer.host_id.clone();
        let ws_drop = ws_id.clone();

        let breadcrumb = if self.files.current_dir.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", self.files.current_dir)
        };

        let mut list_col = v_stack(2.0).w_full();

        if self.files.loading_dir {
            list_col = list_col.child(text_el(12.0, theme.fg_muted, "Loading directory..."));
        } else if let Some(listing) = &self.files.listing {
            if listing.entries.is_empty() {
                list_col = list_col.child(text_el(
                    12.0,
                    theme.fg_muted,
                    "Empty folder. Drop local files here to upload.",
                ));
            } else {
                for entry in &listing.entries {
                    let is_dir = entry.kind == RemoteFsEntryKind::Directory;
                    let is_file = entry.kind == RemoteFsEntryKind::File;
                    let host_click = peer.host_id.clone();
                    let ws_click = ws_id.clone();
                    let rel_click = entry.relative_path.clone();

                    let is_selected = self
                        .files
                        .preview
                        .as_ref()
                        .is_some_and(|p| p.relative_path == entry.relative_path);

                    let mut actions = h_stack(4.0).flex_shrink_0();

                    if is_file {
                        actions = actions.child(text_el(
                            11.0,
                            theme.fg_muted,
                            format_byte_size(entry.byte_length),
                        ));

                        let host_dl = peer.host_id.clone();
                        let ws_dl = ws_id.clone();
                        let rel_dl = entry.relative_path.clone();

                        actions = actions.child(
                            Button::new(
                                SharedString::from(format!("remote-fs-dl-{}", entry.relative_path)),
                                "",
                            )
                            .size(UiSize::Xs)
                            .secondary()
                            .icon(IconName::Download)
                            .disabled(self.files.transfer_busy)
                            .on_click(cx.listener(
                                move |this, _ev, _window, cx| {
                                    this.download_remote_file_dialog(
                                        host_dl.clone(),
                                        ws_dl.clone(),
                                        rel_dl.clone(),
                                        cx,
                                    );
                                },
                            )),
                        );
                    }

                    let host_del = peer.host_id.clone();
                    let ws_del = ws_id.clone();
                    let rel_del = entry.relative_path.clone();

                    actions = actions.child(
                        Button::new(
                            SharedString::from(format!("remote-fs-del-{}", entry.relative_path)),
                            "",
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .icon(IconName::Trash)
                        .on_click(cx.listener(
                            move |this, _ev, _window, cx| {
                                this.delete_remote_entry(
                                    host_del.clone(),
                                    ws_del.clone(),
                                    rel_del.clone(),
                                    cx,
                                );
                            },
                        )),
                    );

                    let icon_name = if is_dir {
                        IconName::Folder
                    } else {
                        IconName::FileText
                    };

                    let row = h_between_gap(8.0)
                        .id(SharedString::from(format!(
                            "remote-fs-row-{}",
                            entry.relative_path
                        )))
                        .w_full()
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .bg(if is_selected {
                            theme.sidebar_selected
                        } else {
                            Hsla::transparent_black()
                        })
                        .hover(move |s| s.bg(hover_bg))
                        .on_click(cx.listener(move |this, _ev, _window, cx| {
                            if is_dir {
                                this.load_remote_dir(
                                    host_click.clone(),
                                    ws_click.clone(),
                                    rel_click.clone(),
                                    cx,
                                );
                            } else if is_file {
                                this.load_remote_text_file(
                                    host_click.clone(),
                                    ws_click.clone(),
                                    rel_click.clone(),
                                    cx,
                                );
                            }
                        }))
                        .child(
                            h_stack(6.0)
                                .flex_min_w_0()
                                .child(Icon::new(icon_name).size(px(13.0)).color(if is_dir {
                                    theme.accent
                                } else {
                                    theme.fg_muted
                                }))
                                .child(trunc_text(12.5, theme.fg_primary, entry.name.clone())),
                        )
                        .child(actions);

                    list_col = list_col.child(row);
                }
            }
        }

        let left_pane = v_flex()
            .w(px(340.0))
            .flex_shrink_0()
            .h_full()
            .p(px(12.0))
            .gap(px(10.0))
            .on_drop(
                cx.listener(move |this, paths: &ExternalPaths, _window, cx| {
                    this.upload_local_paths(
                        host_drop.clone(),
                        ws_drop.clone(),
                        paths.paths().to_vec(),
                        cx,
                    );
                }),
            )
            .child(ws_bar)
            .child(
                h_between_gap(6.0)
                    .child(
                        h_stack(6.0)
                            .flex_min_w_0()
                            .child(
                                Button::new("remote-fs-up", "Up")
                                    .size(UiSize::Xs)
                                    .secondary()
                                    .icon(IconName::ChevronLeft)
                                    .disabled(self.files.current_dir.is_empty())
                                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                                        this.load_remote_dir(
                                            host_up.clone(),
                                            ws_up.clone(),
                                            parent_dir.clone(),
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                trunc_text(12.0, theme.fg_secondary, breadcrumb)
                                    .font_weight(FontWeight::MEDIUM),
                            ),
                    )
                    .child(
                        h_stack(4.0)
                            .flex_shrink_0()
                            .child(
                                Button::new("remote-fs-upload", "Upload")
                                    .size(UiSize::Xs)
                                    .primary()
                                    .icon(IconName::Upload)
                                    .disabled(self.files.transfer_busy)
                                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                                        this.upload_local_file_dialog(
                                            host_upload.clone(),
                                            ws_upload.clone(),
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("remote-fs-refresh", "")
                                    .size(UiSize::Xs)
                                    .secondary()
                                    .icon(IconName::RefreshCw)
                                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                                        this.load_remote_dir(
                                            host_refresh.clone(),
                                            ws_refresh.clone(),
                                            cur_dir_refresh.clone(),
                                            cx,
                                        );
                                    })),
                            ),
                    ),
            )
            .child(
                h_stack(6.0)
                    .w_full()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.files.mkdir_input.clone()),
                    )
                    .child(
                        Button::new("remote-fs-mkdir", "New Folder")
                            .size(UiSize::Xs)
                            .secondary()
                            .icon(IconName::Plus)
                            .on_click(cx.listener(move |this, _ev, _window, cx| {
                                this.create_remote_folder(host_mkdir.clone(), ws_mkdir.clone(), cx);
                            })),
                    ),
            )
            .child(Divider::horizontal())
            .child(
                div()
                    .id("remote-fs-list-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .child(list_col),
            );

        // Right preview pane
        let right_pane = if self.files.loading_file {
            v_flex()
                .flex_1()
                .h_full()
                .items_center()
                .justify_center()
                .child(text_el(13.0, theme.fg_muted, "Loading file..."))
        } else if let Some(preview) = &self.files.preview {
            let copy_text = self.files.preview_text.clone();
            let preview_text = self.files.preview_text.clone();
            let host_dl = peer.host_id.clone();
            let ws_dl = ws_id.clone();
            let rel_dl = preview.relative_path.clone();

            v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .p(px(16.0))
                .gap(px(10.0))
                .child(
                    h_between_gap(8.0)
                        .child(
                            h_stack(8.0)
                                .flex_min_w_0()
                                .child(
                                    trunc_text(
                                        13.0,
                                        theme.fg_primary,
                                        preview.relative_path.clone(),
                                    )
                                    .font_weight(FontWeight::SEMIBOLD),
                                )
                                .child(
                                    Badge::new(format_byte_size(preview.byte_length))
                                        .tone(UiTone::Neutral),
                                ),
                        )
                        .child(
                            h_stack(6.0)
                                .flex_shrink_0()
                                .child(
                                    Button::new("remote-preview-copy", "Copy")
                                        .size(UiSize::Xs)
                                        .secondary()
                                        .icon(IconName::Copy)
                                        .on_click(cx.listener(move |this, _ev, _window, cx| {
                                            copy_to_clipboard_toast(
                                                &this.overlays,
                                                copy_text.clone(),
                                                "Copied file contents",
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new("remote-preview-download", "Download")
                                        .size(UiSize::Xs)
                                        .primary()
                                        .icon(IconName::Download)
                                        .disabled(self.files.transfer_busy)
                                        .on_click(cx.listener(move |this, _ev, _window, cx| {
                                            this.download_remote_file_dialog(
                                                host_dl.clone(),
                                                ws_dl.clone(),
                                                rel_dl.clone(),
                                                cx,
                                            );
                                        })),
                                ),
                        ),
                )
                .child(Divider::horizontal())
                .child(
                    div()
                        .id("remote-fs-preview-scroll")
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .overflow_y_scroll()
                        .p(px(12.0))
                        .rounded(px(8.0))
                        .bg(theme.bg_panel)
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(12.0))
                        .text_color(theme.fg_primary)
                        .child(preview_text),
                )
        } else {
            v_flex()
                .flex_1()
                .h_full()
                .items_center()
                .justify_center()
                .child(text_el(
                    13.0,
                    theme.fg_muted,
                    "Select a text file to preview, or drag local files onto the list to upload.",
                ))
        };

        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(left_pane)
            .child(div().w(px(1.0)).h_full().bg(theme.border_subtle))
            .child(right_pane)
            .into_any_element()
    }
}

fn join_remote_rel(dir: &str, name: &str) -> String {
    let clean_dir = dir.trim_matches('/');
    let clean_name = name.trim_matches('/');

    if clean_dir.is_empty() {
        clean_name.to_string()
    } else {
        format!("{clean_dir}/{clean_name}")
    }
}

fn parent_remote_rel(dir: &str) -> String {
    let trimmed = dir.trim_matches('/');

    match trimmed.rsplit_once('/') {
        Some((parent, _)) => parent.to_string(),
        None => String::new(),
    }
}
