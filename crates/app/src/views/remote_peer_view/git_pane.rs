//! Remote workspace Git status, diff viewer, branch switcher, and stage/commit/pull/push surface
//! for [`RemotePeerView`].

use std::rc::Rc;

use gpui::{
    AppContext, Context, Entity, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Task, div, px,
};
use gpui_tokio::Tokio;
use nmd_base::id::{DeviceId, WorkspaceId};
use nmd_remote::RemoteTransportError;
use nmd_remote_core::protocol::{
    RemoteCommand, RemoteGitActionKind, RemoteGitActionResult, RemoteGitBranchesPayload,
    RemoteGitDiffPayload, RemoteGitStatusPayload,
};
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Divider, Icon, IconName, TextInputView, UiSize,
    UiTone, h_between_gap, h_stack, h_wrap, text_el, trunc_text, v_flex, v_stack,
};

use crate::app_runtime::DesktopRemotePeerEntry;
use crate::views::remote_peer_view::RemotePeerView;
use crate::views::shell_overlays::OverlayToastExt;

#[derive(Clone, Copy)]
pub(super) enum GitDiffLineTone {
    Added,
    Removed,
    Hunk,
    Context,
}

pub(super) struct RemoteGitState {
    pub(super) workspace_id: Option<WorkspaceId>,
    pub(super) status: Option<RemoteGitStatusPayload>,
    pub(super) branches: Option<RemoteGitBranchesPayload>,
    pub(super) selected_diff_path: Option<String>,
    pub(super) selected_diff_staged: bool,
    pub(super) diff: Option<RemoteGitDiffPayload>,
    pub(super) diff_lines: Rc<[(GitDiffLineTone, SharedString)]>,
    pub(super) loading_status: bool,
    pub(super) loading_diff: bool,
    pub(super) action_busy: bool,
    pub(super) commit_input: Entity<TextInputView>,
    pub(super) status_task: Option<Task<()>>,
    pub(super) diff_task: Option<Task<()>>,
}

impl RemoteGitState {
    pub(super) fn new(cx: &mut Context<RemotePeerView>) -> Self {
        let commit_input = cx.new(|cx| TextInputView::with_rounded("Commit message...", "", cx));

        Self {
            workspace_id: None,
            status: None,
            branches: None,
            selected_diff_path: None,
            selected_diff_staged: false,
            diff: None,
            diff_lines: Rc::from([]),
            loading_status: false,
            loading_diff: false,
            action_busy: false,
            commit_input,
            status_task: None,
            diff_task: None,
        }
    }

    pub(super) fn cancel_tasks(&mut self) {
        self.status_task = None;
        self.diff_task = None;
        self.loading_status = false;
        self.loading_diff = false;
    }

    pub(super) fn reset_for_host(&mut self) {
        self.cancel_tasks();
        self.workspace_id = None;
        self.status = None;
        self.branches = None;
        self.selected_diff_path = None;
        self.diff = None;
        self.diff_lines = Rc::from([]);
    }

    pub(super) fn clear_diff(&mut self) {
        self.diff = None;
        self.diff_lines = Rc::from([]);
    }
}

struct RemoteGitActionRequest {
    host_id: DeviceId,
    workspace_id: WorkspaceId,
    action: RemoteGitActionKind,
    paths: Vec<String>,
    message: Option<String>,
    branch: Option<String>,
}

impl RemotePeerView {
    pub(super) fn ensure_git_loaded(
        &mut self,
        peer: &DesktopRemotePeerEntry,
        cx: &mut Context<Self>,
    ) {
        let desired_ws = self
            .git
            .workspace_id
            .as_ref()
            .filter(|id| peer.workspaces.iter().any(|ws| &ws.id == *id))
            .cloned()
            .or_else(|| peer.workspaces.first().map(|ws| ws.id.clone()));

        if desired_ws != self.git.workspace_id {
            self.git.workspace_id = desired_ws.clone();
            self.git.status = None;
            self.git.branches = None;
            self.git.clear_diff();
            self.git.selected_diff_path = None;
        }

        if let Some(ws_id) = desired_ws
            && self.git.status.is_none()
            && !self.git.loading_status
        {
            self.load_remote_git_status(peer.host_id.clone(), ws_id, cx);
        }
    }

    pub(super) fn load_remote_git_status(
        &mut self,
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        self.git.workspace_id = Some(workspace_id.clone());
        self.git.loading_status = true;

        let expected_ws = workspace_id.clone();

        let task = Tokio::spawn(cx, async move {
            let status_fut = manager.request(
                host_id.clone(),
                RemoteCommand::WorkspaceGitStatus {
                    workspace_id: workspace_id.clone(),
                },
            );

            let branches_fut = manager.request(
                host_id,
                RemoteCommand::WorkspaceGitBranches { workspace_id },
            );

            let (status_raw, branches_raw) = tokio::join!(status_fut, branches_fut);
            let status = serde_json::from_value::<RemoteGitStatusPayload>(status_raw?)
                .map_err(|err| RemoteTransportError::Core(err.into()))?;
            let branches = branches_raw
                .ok()
                .and_then(|val| serde_json::from_value::<RemoteGitBranchesPayload>(val).ok());

            Ok::<_, RemoteTransportError>((status, branches))
        });

        self.git.status_task = Some(cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| {
                if this.git.workspace_id.as_ref() != Some(&expected_ws) {
                    return;
                }

                this.git.loading_status = false;
                this.git.status_task = None;

                match res {
                    Ok(Ok((status, branches))) => {
                        this.git.status = Some(status);
                        this.git.branches = branches;
                    }
                    Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                    Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
                }

                cx.notify();
            });
        }));
    }

    fn load_remote_git_diff(
        &mut self,
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        path: Option<String>,
        staged: bool,
        cx: &mut Context<Self>,
    ) {
        if self.git.selected_diff_path == path
            && self.git.selected_diff_staged == staged
            && self.git.diff.is_some()
            && !self.git.loading_diff
        {
            return;
        }

        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        self.git.selected_diff_path = path.clone();
        self.git.selected_diff_staged = staged;
        self.git.loading_diff = true;
        cx.notify();

        let task = Tokio::spawn(cx, async move {
            let val = manager
                .request(
                    host_id,
                    RemoteCommand::WorkspaceGitDiff {
                        workspace_id,
                        path,
                        staged: Some(staged),
                        max_bytes: None,
                    },
                )
                .await?;

            serde_json::from_value::<RemoteGitDiffPayload>(val)
                .map_err(|err| RemoteTransportError::Core(err.into()))
        });

        self.git.diff_task = Some(cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| {
                this.git.loading_diff = false;
                this.git.diff_task = None;

                match res {
                    Ok(Ok(diff)) => {
                        this.git.diff_lines = parse_diff_lines(&diff.diff);
                        this.git.diff = Some(diff);
                    }
                    Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                    Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
                }

                cx.notify();
            });
        }));
    }

    fn run_remote_git_action(&mut self, req: RemoteGitActionRequest, cx: &mut Context<Self>) {
        if self.git.action_busy {
            return;
        }

        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        self.git.action_busy = true;
        cx.notify();

        let reload_host = req.host_id.clone();
        let reload_ws = req.workspace_id.clone();
        let clear_commit = req.action == RemoteGitActionKind::Commit;

        let task = Tokio::spawn(cx, async move {
            let val = manager
                .request(
                    req.host_id,
                    RemoteCommand::WorkspaceGitAction {
                        workspace_id: req.workspace_id,
                        action: req.action,
                        paths: req.paths,
                        message: req.message,
                        branch: req.branch,
                    },
                )
                .await?;

            serde_json::from_value::<RemoteGitActionResult>(val)
                .map_err(|err| RemoteTransportError::Core(err.into()))
        });

        cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| {
                this.git.action_busy = false;

                match res {
                    Ok(Ok(out)) if out.ok => {
                        if clear_commit {
                            this.git
                                .commit_input
                                .update(cx, |input, cx| input.set_value("", cx));
                        }

                        this.git.clear_diff();
                        this.load_remote_git_status(reload_host, reload_ws, cx);
                    }
                    Ok(Ok(out)) => {
                        let detail = if !out.stderr.trim().is_empty() {
                            out.stderr.trim().to_string()
                        } else {
                            out.stdout.trim().to_string()
                        };

                        this.overlays.toast_err(detail, None, cx);
                    }
                    Ok(Err(err)) => this.overlays.toast_err(err.to_string(), None, cx),
                    Err(err) => this.overlays.toast_err(err.to_string(), None, cx),
                }

                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_git_surface(
        &self,
        peer: &DesktopRemotePeerEntry,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let hover_bg = theme.sidebar_hover;

        let active_ws_id = self
            .git
            .workspace_id
            .clone()
            .or_else(|| peer.workspaces.first().map(|ws| ws.id.clone()));

        let mut ws_bar = h_wrap(6.0);

        for ws in &peer.workspaces {
            let selected = active_ws_id.as_ref() == Some(&ws.id);
            let host_id = peer.host_id.clone();
            let ws_id = ws.id.clone();

            let btn = Button::new(
                SharedString::from(format!("remote-git-ws-{}", ws.id.as_str())),
                ws.name.clone(),
            )
            .size(UiSize::Xs)
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                if this.git.workspace_id.as_ref() == Some(&ws_id) {
                    return;
                }

                this.git.clear_diff();
                this.git.selected_diff_path = None;
                this.load_remote_git_status(host_id.clone(), ws_id.clone(), cx);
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

        let host_refresh = peer.host_id.clone();
        let ws_refresh = ws_id.clone();
        let host_pull = peer.host_id.clone();
        let ws_pull = ws_id.clone();
        let host_push = peer.host_id.clone();
        let ws_push = ws_id.clone();
        let host_commit = peer.host_id.clone();
        let ws_commit = ws_id.clone();

        let branch_label = self
            .git
            .status
            .as_ref()
            .and_then(|s| s.branch.clone().or_else(|| s.commit_short.clone()))
            .unwrap_or_else(|| "Not a Git repo".to_string());

        let ahead_behind = self.git.status.as_ref().and_then(|s| {
            (s.ahead > 0 || s.behind > 0).then(|| format!("↑{} ↓{}", s.ahead, s.behind))
        });

        let mut branches_row = h_wrap(4.0);

        if let Some(branches) = &self.git.branches {
            for b in branches.branches.iter().take(8) {
                let host_co = peer.host_id.clone();
                let ws_co = ws_id.clone();
                let branch_name = b.name.clone();

                let btn = Button::new(
                    SharedString::from(format!("remote-git-branch-{}", b.name)),
                    b.name.clone(),
                )
                .size(UiSize::Xs)
                .disabled(b.current || self.git.action_busy)
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.run_remote_git_action(
                        RemoteGitActionRequest {
                            host_id: host_co.clone(),
                            workspace_id: ws_co.clone(),
                            action: RemoteGitActionKind::Checkout,
                            paths: Vec::new(),
                            message: None,
                            branch: Some(branch_name.clone()),
                        },
                        cx,
                    );
                }));

                branches_row = branches_row.child(if b.current {
                    btn.primary()
                } else {
                    btn.secondary()
                });
            }
        }

        let mut files_col = v_stack(3.0).w_full();

        if self.git.loading_status {
            files_col = files_col.child(text_el(12.0, theme.fg_muted, "Loading Git status..."));
        } else if let Some(status) = &self.git.status {
            if !status.is_repo {
                files_col = files_col.child(text_el(
                    12.5,
                    theme.fg_muted,
                    "This workspace is not a Git repository.",
                ));
            } else if status.files.is_empty() {
                files_col = files_col.child(text_el(12.5, theme.fg_muted, "Working tree clean."));
            } else {
                for file in &status.files {
                    let is_selected = self.git.selected_diff_path.as_deref()
                        == Some(file.path.as_str())
                        && self.git.selected_diff_staged == file.staged;
                    let host_diff = peer.host_id.clone();
                    let ws_diff = ws_id.clone();
                    let path_diff = file.path.clone();
                    let diff_staged = file.staged;

                    let host_act = peer.host_id.clone();
                    let ws_act = ws_id.clone();
                    let path_act = file.path.clone();

                    let next_action = if file.staged && !file.unstaged {
                        RemoteGitActionKind::Unstage
                    } else {
                        RemoteGitActionKind::Stage
                    };

                    let act_label = if next_action == RemoteGitActionKind::Unstage {
                        "Unstage"
                    } else {
                        "Stage"
                    };

                    let badge_text = if file.untracked {
                        "U"
                    } else if file.staged && !file.unstaged {
                        "Staged"
                    } else {
                        "Modified"
                    };

                    let badge_tone = if file.staged && !file.unstaged {
                        UiTone::Ok
                    } else {
                        UiTone::Warn
                    };

                    let row = h_between_gap(6.0)
                        .id(SharedString::from(format!("remote-git-file-{}", file.path)))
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
                            this.load_remote_git_diff(
                                host_diff.clone(),
                                ws_diff.clone(),
                                Some(path_diff.clone()),
                                diff_staged,
                                cx,
                            );
                        }))
                        .child(trunc_text(12.0, theme.fg_primary, file.path.clone()))
                        .child(
                            h_stack(4.0)
                                .flex_shrink_0()
                                .child(Badge::new(badge_text).tone(badge_tone))
                                .child(
                                    Button::new(
                                        SharedString::from(format!(
                                            "remote-git-stage-{}",
                                            file.path
                                        )),
                                        act_label,
                                    )
                                    .size(UiSize::Xs)
                                    .secondary()
                                    .disabled(self.git.action_busy)
                                    .on_click(cx.listener(
                                        move |this, _ev, _window, cx| {
                                            this.run_remote_git_action(
                                                RemoteGitActionRequest {
                                                    host_id: host_act.clone(),
                                                    workspace_id: ws_act.clone(),
                                                    action: next_action,
                                                    paths: vec![path_act.clone()],
                                                    message: None,
                                                    branch: None,
                                                },
                                                cx,
                                            );
                                        },
                                    )),
                                ),
                        );

                    files_col = files_col.child(row);
                }
            }
        }

        let left_pane = v_flex()
            .w(px(360.0))
            .flex_shrink_0()
            .h_full()
            .p(px(12.0))
            .gap(px(10.0))
            .child(ws_bar)
            .child(
                h_between_gap(8.0)
                    .child(
                        h_stack(6.0)
                            .child(
                                Icon::new(IconName::GitBranch)
                                    .size(px(14.0))
                                    .color(theme.accent),
                            )
                            .child(
                                text_el(12.5, theme.fg_primary, branch_label)
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .children(ahead_behind.map(|ab| Badge::new(ab).tone(UiTone::Accent))),
                    )
                    .child(
                        h_stack(4.0)
                            .flex_shrink_0()
                            .child(
                                Button::new("remote-git-pull", "Pull")
                                    .size(UiSize::Xs)
                                    .secondary()
                                    .disabled(self.git.action_busy)
                                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                                        this.run_remote_git_action(
                                            RemoteGitActionRequest {
                                                host_id: host_pull.clone(),
                                                workspace_id: ws_pull.clone(),
                                                action: RemoteGitActionKind::Pull,
                                                paths: Vec::new(),
                                                message: None,
                                                branch: None,
                                            },
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("remote-git-push", "Push")
                                    .size(UiSize::Xs)
                                    .secondary()
                                    .disabled(self.git.action_busy)
                                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                                        this.run_remote_git_action(
                                            RemoteGitActionRequest {
                                                host_id: host_push.clone(),
                                                workspace_id: ws_push.clone(),
                                                action: RemoteGitActionKind::Push,
                                                paths: Vec::new(),
                                                message: None,
                                                branch: None,
                                            },
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("remote-git-refresh", "")
                                    .size(UiSize::Xs)
                                    .secondary()
                                    .icon(IconName::RefreshCw)
                                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                                        this.load_remote_git_status(
                                            host_refresh.clone(),
                                            ws_refresh.clone(),
                                            cx,
                                        );
                                    })),
                            ),
                    ),
            )
            .child(branches_row)
            .child(Divider::horizontal())
            .child(
                div()
                    .id("remote-git-files-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .child(files_col),
            )
            .child(Divider::horizontal())
            .child(
                h_stack(6.0)
                    .w_full()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.git.commit_input.clone()),
                    )
                    .child(
                        Button::new("remote-git-commit", "Commit")
                            .size(UiSize::Xs)
                            .primary()
                            .disabled(self.git.action_busy)
                            .on_click(cx.listener(move |this, _ev, _window, cx| {
                                let msg = this.git.commit_input.read(cx).text().trim().to_string();

                                if msg.is_empty() {
                                    this.overlays.toast_err(
                                        "Enter a commit message first",
                                        None,
                                        cx,
                                    );
                                    return;
                                }

                                this.run_remote_git_action(
                                    RemoteGitActionRequest {
                                        host_id: host_commit.clone(),
                                        workspace_id: ws_commit.clone(),
                                        action: RemoteGitActionKind::Commit,
                                        paths: Vec::new(),
                                        message: Some(msg),
                                        branch: None,
                                    },
                                    cx,
                                );
                            })),
                    ),
            );

        // Right diff pane
        let right_pane = if self.git.loading_diff {
            v_flex()
                .flex_1()
                .h_full()
                .items_center()
                .justify_center()
                .child(text_el(13.0, theme.fg_muted, "Loading diff..."))
        } else if let Some(diff) = &self.git.diff {
            let mut diff_lines = v_stack(1.0).w_full();

            if self.git.diff_lines.is_empty() {
                diff_lines = diff_lines.child(text_el(
                    12.5,
                    theme.fg_muted,
                    "No diff output for this selection.",
                ));
            } else {
                for (tone, line) in self.git.diff_lines.iter() {
                    let color = match tone {
                        GitDiffLineTone::Added => theme.ok,
                        GitDiffLineTone::Removed => theme.danger,
                        GitDiffLineTone::Hunk => theme.accent,
                        GitDiffLineTone::Context => theme.fg_primary,
                    };

                    diff_lines = diff_lines.child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(12.0))
                            .text_color(color)
                            .child(line.clone()),
                    );
                }
            }

            v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .p(px(16.0))
                .gap(px(10.0))
                .child(
                    h_stack(8.0)
                        .child(
                            text_el(
                                13.0,
                                theme.fg_primary,
                                diff.path.clone().unwrap_or_else(|| "Full Diff".to_string()),
                            )
                            .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(
                            Badge::new(if diff.staged {
                                "Staged"
                            } else {
                                "Working Tree"
                            })
                            .tone(UiTone::Neutral),
                        ),
                )
                .child(Divider::horizontal())
                .child(
                    div()
                        .id("remote-git-diff-scroll")
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .overflow_y_scroll()
                        .p(px(12.0))
                        .rounded(px(8.0))
                        .bg(theme.bg_panel)
                        .child(diff_lines),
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
                    "Select a changed file on the left to inspect its diff.",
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

fn parse_diff_lines(raw: &str) -> Rc<[(GitDiffLineTone, SharedString)]> {
    if raw.trim().is_empty() {
        return Rc::from([]);
    }

    raw.lines()
        .map(|line| {
            let tone = if line.starts_with('+') && !line.starts_with("+++") {
                GitDiffLineTone::Added
            } else if line.starts_with('-') && !line.starts_with("---") {
                GitDiffLineTone::Removed
            } else if line.starts_with("@@") {
                GitDiffLineTone::Hunk
            } else {
                GitDiffLineTone::Context
            };

            (tone, SharedString::from(line.to_string()))
        })
        .collect::<Vec<_>>()
        .into()
}
