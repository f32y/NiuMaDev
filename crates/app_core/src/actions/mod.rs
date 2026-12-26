//! Pure non-GPUI business action planning: tab close confirmation, lifecycle transitions,
//! interaction routing, and prompt submission/rollback decisions.

pub use self::interactions::{
    ArtifactProceedPlan, CancelTurnTarget, InteractionSurface, OpenTargetPlan, PromptResponseKind,
    plan_artifact_proceed, plan_cancel_turn_target, plan_invalid_url, plan_open_target,
};
pub use self::lifecycle::{
    LifecycleEffect, LifecyclePlan, LifecycleRequest, RightSidebarFocusAction, plan_lifecycle,
};
pub use self::prompt_submission::{
    PromptFailureInput, PromptFailureRollbackPlan, PromptStartPhase, PromptSubmitInput,
    PromptSubmitPlan, PromptSurface, plan_prompt_failure_rollback, plan_prompt_submit,
};
pub use self::tab_close::{
    EmptyChatDisposition, EmptyChatDispositionInput, TabBusySummary, TabCloseEffect, TabClosePlan,
    TabClosePrefs, TabCloseScope, bound_drawer_is_busy_or_spawning,
    count_closable_other_workspace_tabs, plan_tab_close, resolve_empty_chat_disposition,
    summarize_busy_tabs, summarize_busy_tabs_excluding,
};

pub mod interactions;
pub mod lifecycle;
pub mod prompt_submission;
pub mod tab_close;

use nmd_protocol::chat::RewindCapabilities;

/// Visual emphasis for a confirmation modal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmToneSpec {
    Neutral,
    Warning,
    Danger,
}

/// Visual emphasis for a transient toast notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastToneSpec {
    Success,
    Info,
    Warning,
    Error,
}

/// Framework-agnostic toast message key resolved to localized text at the UI edge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToastMessage {
    DeleteFailed,
    ArchiveFailed,
    CloseFailed,
    RemoveWorkspaceFailed,
    RenameFailed,
    PinFailed,
    ReorderFailed,
    CreateChatFailed,
    CreateTerminalFailed,
    ToggleDrawerFailed,
    NoProviderConfigured,
    OpenQuestionFailed,
    SubmitApprovalFailed,
    SubmitQuestionFailed,
    RespondUrlFailed,
    StopTurnFailed,
    SendMessageFailed,
    SideChatSendFailed,
    SideChatCreateFailed,
    SideChatPromoteFailed,
    LoadChatFailed,
    SwitchProviderFailed,
    RewindFailed,
    RewindProviderNotFound,
    QueueUpdateFailed,
    QueueSaveFailed,
    QueueSteerFailed,
    QueueResumeFailed,
    OptionUpdateFailed,
    ModeSwitchFailed,
    ActivateWorkspaceFailed,
    ForkFailed,
    ResetFailed,
    PromoteTerminalFailed,
    ChatArchived,
    ChatCopied,
    ChatQuotedToInput,
    SideChatQuotedToInput,
    WorkspaceActivated,
    WorkspaceAdded,
    WorkspaceInvalid,
    WorkspacePathCopied,
    BotCreated,
    BotUpdated,
    BotDeleted,
    BotSaveFailed,
    BotProviderRequired,
    AuthReconnected,
    AuthReconnectFailed,
    CommandCopied,
    ReferenceExists,
    ReferenceNotFound,
    AddedReference { path: String },
    HibernatedAllTabs { count: usize },
    ClosedAllTabs { count: usize },
    ForkedTurn { turn: u32 },
    Custom { title: String },
}

/// Fully planned toast notification ready for UI rendering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToastSpec {
    pub tone: ToastToneSpec,
    pub message: ToastMessage,
    pub detail: Option<String>,
}

impl ToastSpec {
    pub fn ok(message: ToastMessage) -> Self {
        Self {
            tone: ToastToneSpec::Success,
            message,
            detail: None,
        }
    }

    pub fn info(message: ToastMessage) -> Self {
        Self {
            tone: ToastToneSpec::Info,
            message,
            detail: None,
        }
    }

    pub fn warn(message: ToastMessage, detail: Option<String>) -> Self {
        Self {
            tone: ToastToneSpec::Warning,
            message,
            detail,
        }
    }

    pub fn err(message: ToastMessage, detail: Option<String>) -> Self {
        Self {
            tone: ToastToneSpec::Error,
            message,
            detail,
        }
    }
}

/// Semantic confirmation dialog payload mapped to localized copy by the desktop UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmKind {
    CloseChat {
        title: String,
        is_busy: bool,
        has_busy_drawer: bool,
    },
    CloseTerminal {
        title: String,
        is_busy: bool,
    },
    CloseChatDrawer {
        title: String,
        is_busy: bool,
    },
    CloseWorkspaceTabs {
        name: String,
        tab_count: usize,
        busy_count: usize,
        has_busy_terminal: bool,
    },
    CloseOtherTabs {
        name: String,
        tab_count: usize,
        busy_count: usize,
        has_busy_terminal: bool,
    },
    CloseWindow {
        busy_count: usize,
        has_busy_terminal: bool,
        quit_app: bool,
    },
    HibernateChat {
        title: String,
        has_busy_drawer: bool,
    },
    HibernateTerminal {
        title: String,
    },
    HibernateWorkspaceChats {
        name: String,
        busy_count: usize,
        has_busy_terminal: bool,
    },
    ArchiveChat {
        title: String,
        has_busy_drawer: bool,
    },
    DeleteSideChat {
        title: String,
        is_busy: bool,
    },
    DeleteChat {
        title: String,
        is_busy: bool,
        has_busy_drawer: bool,
    },
    DeleteWorkspace {
        name: String,
    },
    DeleteBot {
        name: String,
    },
    ForkTurn {
        turn: u32,
        preview: Option<String>,
        is_latest_turn: bool,
    },
    RewindTurn {
        turn: u32,
        preview: Option<String>,
        capabilities: RewindCapabilities,
    },
    CacheExpiredSend {
        elapsed_ms: u64,
        ttl_minutes: u32,
    },
}

impl ConfirmKind {
    /// Returns `true` when opening this confirmation modal should dismiss active settings or
    /// lightbox overlays underneath.
    pub const fn closes_settings_and_lightbox(&self) -> bool {
        matches!(
            self,
            Self::ForkTurn { .. } | Self::RewindTurn { .. } | Self::CacheExpiredSend { .. }
        )
    }
}

/// Confirmation specification paired with the exact effect to run if confirmed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmSpec<A> {
    pub kind: ConfirmKind,
    pub tone: ConfirmToneSpec,
    pub allow_dont_ask_again: bool,
    pub effect: A,
}
