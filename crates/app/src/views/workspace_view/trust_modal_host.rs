//! Redraw-isolated host entity for the workspace script trust confirmation modal.

use std::rc::Rc;

use gpui::{
    ClipboardItem, Context, Empty, Entity, EventEmitter, IntoElement, Render, WeakEntity, Window,
};
use nmd_app_core::PromptSurface;
use nmd_base::id::{ChatId, TranscriptItemId, WorkspaceId};
use nmd_chat_ui::{
    ChatView, TrustModalHandlers, WorkspaceTrustModalData, render_workspace_trust_modal,
};
use nmd_i18n::tr;
use nmd_protocol::trust::{InspectedRepoScriptFile, RepoScriptApprovalMode};
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::WorkspaceConfig;
use nmd_ui::{AnimatedPresence, OverlayMotion};

use crate::views::ShellOverlayState;
use crate::views::app_actions::PromptPayload;
use crate::views::settings_helpers::OverlayToastExt;

/// Pending workspace script trust confirmation paired with the deferred prompt submission.
#[derive(Clone)]
pub(crate) struct PendingTrustApproval {
    pub surface: PromptSurface,
    pub workspace: WorkspaceConfig,
    pub chat_id: ChatId,
    pub workspace_id: WorkspaceId,
    pub provider: ProviderConfig,
    pub payload: PromptPayload,
    pub followups: Vec<PromptPayload>,
    pub optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
    pub bundle_hash: String,
    pub previously_approved: bool,
    pub files: Vec<InspectedRepoScriptFile>,
}

/// Resolution event emitted when the user approves, bypasses, or cancels the trust modal.
pub(super) struct WorkspaceTrustModalEvent {
    pub pending: PendingTrustApproval,
    pub approval: Option<RepoScriptApprovalMode>,
    pub continue_prompt: bool,
}

/// Standalone GPUI entity owning the workspace trust modal animation and selected-file state
/// so inspecting script files never redraws `WorkspaceView`.
pub(super) struct WorkspaceTrustModalHost {
    overlays: Entity<ShellOverlayState>,
    pending: AnimatedPresence<PendingTrustApproval>,
    selected_file_index: usize,
}

impl EventEmitter<WorkspaceTrustModalEvent> for WorkspaceTrustModalHost {}

impl WorkspaceTrustModalHost {
    pub(super) fn new(overlays: Entity<ShellOverlayState>) -> Self {
        Self {
            overlays,
            pending: AnimatedPresence::closed(),
            selected_file_index: 0,
        }
    }

    pub(super) fn open(&mut self, pending: PendingTrustApproval, cx: &mut Context<Self>) {
        self.selected_file_index = 0;
        self.pending.open(pending, cx);
        cx.notify();
    }

    fn resolve(
        &mut self,
        approval: Option<RepoScriptApprovalMode>,
        continue_prompt: bool,
        cx: &mut Context<Self>,
    ) {
        let pending = self.pending.current().map(|(pending, _)| pending.clone());

        self.pending.close(
            OverlayMotion::DIALOG_EXIT_DURATION,
            |this| &mut this.pending,
            cx,
        );

        if let Some(pending) = pending {
            cx.emit(WorkspaceTrustModalEvent {
                pending,
                approval,
                continue_prompt,
            });
        }
    }
}

impl Render for WorkspaceTrustModalHost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some((pending, open)) = self.pending.current() else {
            return Empty.into_any_element();
        };

        let entity = cx.entity();

        render_workspace_trust_modal(
            WorkspaceTrustModalData {
                workspace_name: pending.workspace.name.as_str(),
                provider_name: pending.provider.name.as_str(),
                bundle_hash: pending.bundle_hash.as_str(),
                previously_approved: pending.previously_approved,
                files: &pending.files,
            },
            self.selected_file_index,
            open,
            TrustModalHandlers {
                on_select_file: {
                    let entity = entity.clone();

                    Rc::new(move |idx, _, cx| {
                        entity.update(cx, |this, cx| {
                            if this.selected_file_index != idx {
                                this.selected_file_index = idx;
                                cx.notify();
                            }
                        });
                    })
                },
                on_copy_file: {
                    let entity = entity.clone();

                    Rc::new(move |content, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(content));
                        entity.update(cx, |this, cx| {
                            let msg = tr!(cx, "prompt.trust_copied_toast");
                            this.overlays.toast_ok(msg, None, cx);
                        });
                    })
                },
                on_approve: {
                    let entity = entity.clone();
                    Rc::new(move |mode, _, cx| {
                        entity.update(cx, |this, cx| this.resolve(Some(mode), true, cx));
                    })
                },
                on_continue_without: {
                    let entity = entity.clone();
                    Rc::new(move |_, cx| {
                        entity.update(cx, |this, cx| this.resolve(None, true, cx));
                    })
                },
                on_cancel: Rc::new(move |_, cx| {
                    entity.update(cx, |this, cx| this.resolve(None, false, cx));
                }),
            },
            cx,
        )
        .into_any_element()
    }
}
