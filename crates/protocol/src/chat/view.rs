//! Live chat view projection slots, snapshots, and incremental patch payloads.

use nmd_base::id::{ChatId, TranscriptItemId};
use nmd_base::impl_str_enum;
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::background_tasks::BackgroundTask;
use super::interactions::{PermissionPrompt, QuestionPrompt, UrlPrompt};
use super::session::{
    ChatConfigOption, ChatPhase, ChatSessionStats, ChatTurnMetrics, ContextComposition,
    ContextUsage, PlanStep, PlanStepStatus, QueuePauseReason, QueuedPromptItem, RewindCapabilities,
    SlashCommand, SteeringMode,
};
use super::subagents::SubagentSummary;
use super::transcript::{ArtifactItem, ArtifactStatus, TranscriptItem};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ViewSlots {
    pub phase: ChatPhase,
    pub title: String,
    #[serde(default)]
    pub config_options: Vec<ChatConfigOption>,
    #[serde(default)]
    pub commands: Vec<SlashCommand>,
    #[serde(default)]
    pub plan: Vec<PlanStep>,
    #[serde(default)]
    pub pending_permissions: Vec<PermissionPrompt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_questions: Option<Vec<QuestionPrompt>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_url_elicitations: Option<Vec<UrlPrompt>>,
    pub usage: Option<ContextUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_composition: Option<ContextComposition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_stats: Option<ChatSessionStats>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_metrics: Option<ChatTurnMetrics>,
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_images: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_prompts: Option<Vec<QueuedPromptItem>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_paused_reason: Option<QueuePauseReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steering_mode: Option<SteeringMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_turn_started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model_activity_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents: Option<Vec<SubagentSummary>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_tasks: Option<Vec<BackgroundTask>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_plan_artifact: Option<ArtifactItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_background_tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewind_capabilities: Option<RewindCapabilities>,
}

impl ViewSlots {
    /// Async questions remain answerable without holding up the current turn.
    pub fn first_blocking_question(&self) -> Option<&QuestionPrompt> {
        self.pending_questions
            .as_deref()?
            .iter()
            .find(|prompt| prompt.blocks_turn())
    }

    /// Applies `patch` in place and returns `true` when the corresponding field changed.
    ///
    /// When `collapse_empty_lists` is `true`, empty optional list slots normalize to `None` so
    /// remote JSON snapshots omit empty arrays.
    pub fn apply_patch(&mut self, patch: &ViewSlotPatch, collapse_empty_lists: bool) -> bool {
        fn set_if_changed<T: PartialEq>(target: &mut T, next: T) -> bool {
            if *target == next {
                return false;
            }
            *target = next;
            true
        }

        fn opt_list<T: Clone>(items: &[T], collapse_empty: bool) -> Option<Vec<T>> {
            if collapse_empty && items.is_empty() {
                None
            } else {
                Some(items.to_vec())
            }
        }

        match patch {
            ViewSlotPatch::Phase(value) => set_if_changed(&mut self.phase, *value),
            ViewSlotPatch::Title(value) => set_if_changed(&mut self.title, value.clone()),
            ViewSlotPatch::ConfigOptions(value) => {
                set_if_changed(&mut self.config_options, value.clone())
            }
            ViewSlotPatch::Commands(value) => set_if_changed(&mut self.commands, value.clone()),
            ViewSlotPatch::Plan(value) => set_if_changed(&mut self.plan, value.clone()),
            ViewSlotPatch::PendingPermissions(value) => {
                set_if_changed(&mut self.pending_permissions, value.clone())
            }
            ViewSlotPatch::PendingQuestions(value) => set_if_changed(
                &mut self.pending_questions,
                opt_list(value, collapse_empty_lists),
            ),
            ViewSlotPatch::PendingUrlElicitations(value) => set_if_changed(
                &mut self.pending_url_elicitations,
                opt_list(value, collapse_empty_lists),
            ),
            ViewSlotPatch::Usage(value) => set_if_changed(&mut self.usage, *value),
            ViewSlotPatch::ContextComposition(value) => {
                set_if_changed(&mut self.context_composition, value.clone())
            }
            ViewSlotPatch::SessionStats(value) => set_if_changed(&mut self.session_stats, *value),
            ViewSlotPatch::TurnMetrics(value) => {
                set_if_changed(&mut self.turn_metrics, value.clone())
            }
            ViewSlotPatch::LastError(value) => set_if_changed(&mut self.last_error, value.clone()),
            ViewSlotPatch::SupportsImages(value) => {
                set_if_changed(&mut self.supports_images, Some(*value))
            }
            ViewSlotPatch::QueuedPrompts(value) => set_if_changed(
                &mut self.queued_prompts,
                opt_list(value, collapse_empty_lists),
            ),
            ViewSlotPatch::QueuePausedReason(value) => {
                set_if_changed(&mut self.queue_paused_reason, *value)
            }
            ViewSlotPatch::SteeringMode(value) => {
                set_if_changed(&mut self.steering_mode, Some(*value))
            }
            ViewSlotPatch::ActiveTurnStartedAtMs(value) => {
                set_if_changed(&mut self.active_turn_started_at_ms, *value)
            }
            ViewSlotPatch::LastModelActivityAtMs(value) => {
                set_if_changed(&mut self.last_model_activity_at_ms, *value)
            }
            ViewSlotPatch::Subagents(value) => {
                set_if_changed(&mut self.subagents, opt_list(value, collapse_empty_lists))
            }
            ViewSlotPatch::BackgroundTasks(value) => set_if_changed(
                &mut self.background_tasks,
                opt_list(value, collapse_empty_lists),
            ),
            ViewSlotPatch::LatestPlanArtifact(value) => {
                set_if_changed(&mut self.latest_plan_artifact, value.clone())
            }
            ViewSlotPatch::CanBackgroundTools(value) => {
                set_if_changed(&mut self.can_background_tools, Some(*value))
            }
            ViewSlotPatch::RewindCapabilities(value) => {
                set_if_changed(&mut self.rewind_capabilities, Some(*value))
            }
        }
    }
}

/// Returns the non-empty effective display title for a chat, preferring `custom_title`.
pub fn effective_chat_title<'a>(custom_title: Option<&'a str>, title: &'a str) -> Option<&'a str> {
    custom_title
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            let trimmed = title.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ViewCursor {
    pub revision: u64,
    pub start_index: usize,
    pub end_index: usize,
    pub total_items: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ChatSnapshot {
    #[serde(rename = "sessionId")]
    pub chat_id: ChatId,
    pub cursor: ViewCursor,
    pub items: Vec<TranscriptItem>,
    pub slots: ViewSlots,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "key", content = "value", rename_all = "camelCase")]
pub enum ViewSlotPatch {
    Phase(ChatPhase),
    Title(String),
    ConfigOptions(Vec<ChatConfigOption>),
    Commands(Vec<SlashCommand>),
    Plan(Vec<PlanStep>),
    PendingPermissions(Vec<PermissionPrompt>),
    PendingQuestions(Vec<QuestionPrompt>),
    PendingUrlElicitations(Vec<UrlPrompt>),
    Usage(Option<ContextUsage>),
    ContextComposition(Option<ContextComposition>),
    SessionStats(Option<ChatSessionStats>),
    TurnMetrics(Option<ChatTurnMetrics>),
    LastError(Option<String>),
    SupportsImages(bool),
    QueuedPrompts(Vec<QueuedPromptItem>),
    QueuePausedReason(Option<QueuePauseReason>),
    SteeringMode(SteeringMode),
    ActiveTurnStartedAtMs(Option<u64>),
    LastModelActivityAtMs(Option<u64>),
    Subagents(Vec<SubagentSummary>),
    BackgroundTasks(Vec<BackgroundTask>),
    LatestPlanArtifact(Option<ArtifactItem>),
    CanBackgroundTools(bool),
    RewindCapabilities(RewindCapabilities),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ViewOp {
    #[serde(rename_all = "camelCase")]
    AppendText {
        item_id: TranscriptItemId,
        delta: String,
    },
    #[serde(rename_all = "camelCase")]
    SetStreaming {
        item_id: TranscriptItemId,
        streaming: bool,
    },
    #[serde(rename_all = "camelCase")]
    SpliceItems {
        from_index: usize,
        delete_count: usize,
        items: Vec<TranscriptItem>,
    },
    ReplaceSlot {
        slot: ViewSlotPatch,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ChatPatch {
    #[serde(rename = "sessionId")]
    pub chat_id: ChatId,
    pub from_revision: u64,
    pub to_revision: u64,
    pub ops: Vec<ViewOp>,
}

/// Canonical activity summary derived from [`ViewSlots`], shared by desktop and remote projections.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ViewSlotsActivity {
    pub active_subagent_count: usize,
    pub active_background_task_count: usize,
    pub plan_completed: usize,
    pub plan_total: usize,
    pub active_plan_step: Option<String>,
    pub plan_artifact_title: Option<String>,
    pub plan_artifact_summary: Option<String>,
    pub plan_artifact_path: Option<String>,
    pub plan_artifact_awaiting_review: bool,
    pub has_pending_permission: bool,
    pub has_pending_question: bool,
    pub has_pending_url_elicitation: bool,
}

/// Derives active counts, plan progress, plan-review status, and pending interaction flags from `slots`.
pub fn derive_view_slots_activity(slots: &ViewSlots) -> ViewSlotsActivity {
    let active_subagent_count = slots
        .subagents
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|s| s.status.is_active())
        .count();

    let active_background_task_count = slots
        .background_tasks
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|t| t.status.is_active())
        .count();

    let plan_total = slots.plan.len();

    let plan_completed = slots
        .plan
        .iter()
        .filter(|step| step.status == PlanStepStatus::Completed)
        .count();

    let active_plan_step = slots
        .plan
        .iter()
        .find(|step| step.status == PlanStepStatus::InProgress)
        .map(|step| step.content.clone());

    let (
        plan_artifact_title,
        plan_artifact_summary,
        plan_artifact_path,
        plan_artifact_awaiting_review,
    ) = match &slots.latest_plan_artifact {
        Some(art) => (
            Some(art.title.clone()),
            art.summary.clone(),
            art.path.clone(),
            art.request_feedback && art.status == ArtifactStatus::AwaitingReview,
        ),
        None => (None, None, None, false),
    };

    let has_pending_permission = !slots.pending_permissions.is_empty();

    let has_pending_question = slots.first_blocking_question().is_some();
    let has_pending_url_elicitation = slots
        .pending_url_elicitations
        .as_deref()
        .is_some_and(|list| !list.is_empty());

    ViewSlotsActivity {
        active_subagent_count,
        active_background_task_count,
        plan_completed,
        plan_total,
        active_plan_step,
        plan_artifact_title,
        plan_artifact_summary,
        plan_artifact_path,
        plan_artifact_awaiting_review,
        has_pending_permission,
        has_pending_question,
        has_pending_url_elicitation,
    }
}

/// Returns the canonical display title for a pending [`QuestionPrompt`].
pub fn question_prompt_title(question: &QuestionPrompt) -> String {
    question
        .message
        .clone()
        .or_else(|| question.questions.first().map(|q| q.prompt.clone()))
        .unwrap_or_else(|| "Question pending".to_string())
}

/// Unified feed bucket classification shared by desktop FeedView and remote host snapshots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ChatFeedBucket {
    NeedsYou,
    Working,
    Unread,
    Earlier,
}

impl_str_enum!(ChatFeedBucket {
    NeedsYou => "needs_you",
    Working => "working",
    Unread => "unread",
    Earlier => "earlier",
});

impl ChatFeedBucket {
    pub const fn sort_rank(self) -> u8 {
        match self {
            Self::NeedsYou => 0,
            Self::Working => 1,
            Self::Unread => 2,
            Self::Earlier => 3,
        }
    }
}

/// Classifies a chat into its canonical feed bucket with consistent precedence across desktop and remote:
/// 1. Explicit pending blocker or `AwaitingPermission` -> `NeedsYou`
/// 2. Active turn, subagent, or background task -> `Working`
/// 3. Plan artifact awaiting user review -> `NeedsYou`
/// 4. Unread updates -> `Unread`
/// 5. Otherwise -> `Earlier`
pub fn classify_chat_feed_bucket(
    phase: ChatPhase,
    is_hibernated: bool,
    has_pending_blocker: bool,
    active_subagent_count: usize,
    active_background_task_count: usize,
    plan_artifact_awaiting_review: bool,
    has_unread: bool,
) -> ChatFeedBucket {
    if phase == ChatPhase::AwaitingPermission || has_pending_blocker {
        ChatFeedBucket::NeedsYou
    } else if (!is_hibernated && phase.is_working())
        || active_subagent_count > 0
        || active_background_task_count > 0
    {
        ChatFeedBucket::Working
    } else if plan_artifact_awaiting_review {
        ChatFeedBucket::NeedsYou
    } else if has_unread {
        ChatFeedBucket::Unread
    } else {
        ChatFeedBucket::Earlier
    }
}
