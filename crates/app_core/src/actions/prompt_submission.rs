//! Pure prompt submission and pre-patch failure rollback planning shared by main and side chats.

use nmd_protocol::chat::ChatPhase;

use crate::actions::{ToastMessage, ToastSpec};

/// Target conversation surface for prompt submission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptSurface {
    MainChat,
    SideChat,
}

/// Initial optimistic status applied when submitting a prompt to an idle session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptStartPhase {
    Starting,
    Prompting,
}

impl PromptStartPhase {
    pub fn to_chat_phase(self) -> ChatPhase {
        match self {
            Self::Starting => ChatPhase::Starting,
            Self::Prompting => ChatPhase::Prompting,
        }
    }
}

/// Inputs for planning optimistic state updates and trust checks before dispatching a prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptSubmitInput {
    pub surface: PromptSurface,
    pub is_live: bool,
    pub effective_phase: ChatPhase,
    pub has_pending_trust_check: bool,
    pub should_prepare_workspace_trust: bool,
}

/// Planned submission steps executed by the desktop UI host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptSubmitPlan {
    QueueBehindPendingTrustCheck,
    Proceed {
        start_phase: Option<PromptStartPhase>,
        push_optimistic: bool,
        show_starting_label: bool,
        run_workspace_trust_check: bool,
    },
}

/// Inputs describing a prompt submission failure before runtime state patches take over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptFailureInput {
    pub surface: PromptSurface,
    pub is_auth_required: bool,
    pub error_message: String,
    pub had_content_before_submit: bool,
    pub pane_empty_after_rollback: bool,
}

/// Planned rollback mutations and user notification after a prompt submission failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptFailureRollbackPlan {
    pub next_phase: ChatPhase,
    pub clear_last_activity: bool,
    pub retain_retry_prompt: bool,
    pub toast: Option<ToastSpec>,
}

/// Computes optimistic status, optimistic echo, and workspace-trust steps for prompt submission.
pub fn plan_prompt_submit(input: PromptSubmitInput) -> PromptSubmitPlan {
    if input.has_pending_trust_check {
        return PromptSubmitPlan::QueueBehindPendingTrustCheck;
    }

    let needs_start = !input.is_live || input.effective_phase == ChatPhase::AuthRequired;
    let is_running = input.effective_phase.is_working();

    let start_phase = (!is_running).then_some(if needs_start {
        PromptStartPhase::Starting
    } else {
        PromptStartPhase::Prompting
    });

    PromptSubmitPlan::Proceed {
        start_phase,
        push_optimistic: !is_running,
        show_starting_label: needs_start,
        run_workspace_trust_check: !input.is_live && input.should_prepare_workspace_trust,
    }
}

/// Computes status transition, activity reset, retry retention, and toast on submission failure.
pub fn plan_prompt_failure_rollback(input: PromptFailureInput) -> PromptFailureRollbackPlan {
    let clear_last_activity = !input.had_content_before_submit && input.pane_empty_after_rollback;

    if input.is_auth_required {
        let toast = match input.surface {
            PromptSurface::MainChat => None,
            PromptSurface::SideChat => Some(ToastSpec::err(
                ToastMessage::SideChatSendFailed,
                Some(input.error_message),
            )),
        };

        return PromptFailureRollbackPlan {
            next_phase: ChatPhase::AuthRequired,
            clear_last_activity,
            retain_retry_prompt: true,
            toast,
        };
    }

    let message = match input.surface {
        PromptSurface::MainChat => ToastMessage::SendMessageFailed,
        PromptSurface::SideChat => ToastMessage::SideChatSendFailed,
    };

    PromptFailureRollbackPlan {
        next_phase: ChatPhase::Error,
        clear_last_activity,
        retain_retry_prompt: false,
        toast: Some(ToastSpec::err(message, Some(input.error_message))),
    }
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::ChatPhase;

    use super::*;
    use crate::actions::ToastToneSpec;

    #[test]
    fn prompt_submit_uses_starting_when_cold_or_auth_required_for_both_surfaces() {
        for surface in [PromptSurface::MainChat, PromptSurface::SideChat] {
            let cold = plan_prompt_submit(PromptSubmitInput {
                surface,
                is_live: false,
                effective_phase: ChatPhase::Idle,
                has_pending_trust_check: false,
                should_prepare_workspace_trust: true,
            });

            assert_eq!(
                cold,
                PromptSubmitPlan::Proceed {
                    start_phase: Some(PromptStartPhase::Starting),
                    push_optimistic: true,
                    show_starting_label: true,
                    run_workspace_trust_check: true,
                }
            );

            let live_ready = plan_prompt_submit(PromptSubmitInput {
                surface,
                is_live: true,
                effective_phase: ChatPhase::Ready,
                has_pending_trust_check: false,
                should_prepare_workspace_trust: true,
            });

            assert_eq!(
                live_ready,
                PromptSubmitPlan::Proceed {
                    start_phase: Some(PromptStartPhase::Prompting),
                    push_optimistic: true,
                    show_starting_label: false,
                    run_workspace_trust_check: false,
                }
            );

            let running = plan_prompt_submit(PromptSubmitInput {
                surface,
                is_live: true,
                effective_phase: ChatPhase::Prompting,
                has_pending_trust_check: false,
                should_prepare_workspace_trust: false,
            });

            assert_eq!(
                running,
                PromptSubmitPlan::Proceed {
                    start_phase: None,
                    push_optimistic: false,
                    show_starting_label: false,
                    run_workspace_trust_check: false,
                }
            );
        }
    }

    #[test]
    fn prompt_submit_queues_behind_pending_trust_check() {
        let plan = plan_prompt_submit(PromptSubmitInput {
            surface: PromptSurface::MainChat,
            is_live: false,
            effective_phase: ChatPhase::Starting,
            has_pending_trust_check: true,
            should_prepare_workspace_trust: true,
        });
        assert_eq!(plan, PromptSubmitPlan::QueueBehindPendingTrustCheck);
    }

    #[test]
    fn prompt_failure_rollback_handles_auth_and_error_consistently() {
        let main_auth = plan_prompt_failure_rollback(PromptFailureInput {
            surface: PromptSurface::MainChat,
            is_auth_required: true,
            error_message: "login expired".to_string(),
            had_content_before_submit: false,
            pane_empty_after_rollback: true,
        });
        assert_eq!(main_auth.next_phase, ChatPhase::AuthRequired);
        assert!(main_auth.clear_last_activity);
        assert!(main_auth.retain_retry_prompt);
        assert!(main_auth.toast.is_none());

        let side_err = plan_prompt_failure_rollback(PromptFailureInput {
            surface: PromptSurface::SideChat,
            is_auth_required: false,
            error_message: "boom".to_string(),
            had_content_before_submit: true,
            pane_empty_after_rollback: false,
        });

        assert_eq!(side_err.next_phase, ChatPhase::Error);
        assert!(!side_err.clear_last_activity);
        assert!(!side_err.retain_retry_prompt);
        assert_eq!(
            side_err.toast,
            Some(ToastSpec {
                tone: ToastToneSpec::Error,
                message: ToastMessage::SideChatSendFailed,
                detail: Some("boom".to_string()),
            })
        );
    }
}
