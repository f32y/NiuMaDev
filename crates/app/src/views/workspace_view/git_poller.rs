//! Active git-branch refresh and busy-turn periodic branch polling for [`WorkspaceView`].

use gpui::{App, Context};
use nmd_storage::preferences::StatusBarItemId;

use crate::views::workspace_view::{BUSY_GIT_BRANCH_POLL_INTERVAL, WorkspaceView};

impl WorkspaceView {
    pub fn refresh_active_git_branch(&mut self, cx: &mut Context<Self>) {
        if let Some(chat) = self.last_slice.active_chat.clone()
            && !chat.hibernated
        {
            self.fetch_git_branch(chat.cwd, cx);
        }
    }

    pub(super) fn should_poll_git_branch(&self, cx: &App) -> bool {
        if !self.window_runtime.window_visible || !self.window_active {
            return false;
        }
        let Some(chat) = self
            .last_slice
            .active_chat
            .as_ref()
            .filter(|c| !c.hibernated)
        else {
            return false;
        };

        let show_git = self
            .store
            .read(cx)
            .status_bar_prefs_slice()
            .items
            .iter()
            .any(|i| i.id == StatusBarItemId::GitBranch && i.visible);

        if !show_git {
            return false;
        }

        let phase = self
            .cached_views
            .get(&chat.chat_id)
            .map_or(chat.phase, |e| e.pane.read(cx).slots().phase);

        phase.is_active_turn()
    }

    pub(super) fn sync_git_branch_polling(&mut self, cx: &mut Context<Self>) {
        if !self.should_poll_git_branch(cx) {
            self.git_poll_task = None;
            return;
        }
        if self.git_poll_task.is_some() {
            return;
        }

        self.git_poll_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(BUSY_GIT_BRANCH_POLL_INTERVAL)
                    .await;

                let keep = this
                    .update(cx, |this, cx| {
                        if !this.should_poll_git_branch(cx) {
                            this.git_poll_task = None;
                            return false;
                        }
                        this.refresh_active_git_branch(cx);
                        true
                    })
                    .unwrap_or(false);

                if !keep {
                    break;
                }
            }
        }));
    }
}
