//! Pure desktop shell summary models, persisted desktop UI state, navigation history,
//! background view LRU, right-panel split geometry, and workspace tab ordering helpers.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::time::Duration;

use nmd_base::id::{
    BotId, ChatId, ExternalChatId, ProviderId, TerminalId, TerminalProfileId, TranscriptItemId,
    WorkspaceId,
};
use nmd_base::{FieldPatch, define_patch};
use nmd_platform::path::normalize_path_for_compare;
use nmd_protocol::bot::{BotSessionMeta, BotSessionMode};
use nmd_protocol::chat::{
    ChatBackendMeta, ChatFeedBucket, ChatPhase, PermissionDecision, StoredComposerDraft,
    TurnOutcome, classify_chat_feed_bucket,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::state::FrameRateLimit;
use nmd_protocol::terminal::{
    DEFAULT_TERMINAL_DRAWER_HEIGHT, MAX_TERMINAL_DRAWER_HEIGHT, MIN_TERMINAL_DRAWER_HEIGHT,
};
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_storage::preferences::AppPreferences;
use nmd_storage::records::{ChatRecord, TerminalPlacement, TerminalRecord, WorkspaceConfig};
use serde::{Deserialize, Serialize};

use crate::window_bounds::PersistedWindowBounds;

pub const DESKTOP_UI_STATE_KEY: &str = "desktop_ui";
pub const HIDDEN_PUBLISHER_COALESCE_MS: u64 = 150;
pub const SIDEBAR_DEFAULT_WIDTH: f32 = 240.0;
pub const SIDEBAR_MIN_WIDTH: f32 = 200.0;
pub const SIDEBAR_MAX_WIDTH: f32 = 400.0;
pub const RIGHT_PANEL_DEFAULT_WIDTH: f32 = 420.0;
pub const RIGHT_PANEL_MIN_WIDTH: f32 = 300.0;
pub const MAIN_COLUMN_MIN_WIDTH: f32 = 340.0;
pub const RIGHT_PANEL_DEFAULT_RATIO: f32 = 0.42;
pub const RIGHT_PANEL_MIN_RATIO: f32 = 0.05;
pub const RIGHT_PANEL_MAX_RATIO: f32 = 0.95;
const RIGHT_PANEL_RATIO_BPS_SCALE: f32 = 10_000.0;
pub const MAX_CACHED_BACKGROUND_VIEWS: usize = 5;
pub const MAX_NAV_HISTORY: usize = 64;
const PERSISTED_SIDEBAR_DEFAULT_WIDTH: u32 = 268;
const PERSISTED_SIDEBAR_MIN_WIDTH: u32 = 160;
const PERSISTED_SIDEBAR_MAX_WIDTH: u32 = 640;
const PERSISTED_RIGHT_PANEL_DEFAULT_WIDTH: u32 = 420;
const PERSISTED_RIGHT_PANEL_MIN_WIDTH: u32 = 300;
const PERSISTED_RIGHT_PANEL_MIN_RATIO_BPS: u16 = 500;
const PERSISTED_RIGHT_PANEL_MAX_RATIO_BPS: u16 = 9_500;
const CHAT_TAB_ORDER_PREFIX: &str = "chat:";
const TERMINAL_TAB_ORDER_PREFIX: &str = "terminal:";

/// 6-state runtime lifecycle of a terminal tab or chat drawer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum TerminalRuntimeState {
    #[default]
    Dormant,
    Hibernated,
    Spawning,
    Running,
    Exited(Option<i32>),
    SpawnFailed(String),
}

/// Unified shell metadata for one terminal workspace tab or chat bottom drawer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalSummary {
    pub id: TerminalId,
    pub workspace_id: WorkspaceId,
    pub placement: TerminalPlacement,
    pub profile_id: Option<TerminalProfileId>,
    pub cwd: String,
    pub shell: String,
    pub title: String,
    pub custom_title: Option<String>,
    pub hibernated: bool,
    pub state: TerminalRuntimeState,
    pub busy: bool,
    pub uses_conpty: bool,
    pub cols: u16,
    pub rows: u16,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl From<TerminalRecord> for TerminalSummary {
    fn from(record: TerminalRecord) -> Self {
        let state = if record.hibernated {
            TerminalRuntimeState::Hibernated
        } else {
            TerminalRuntimeState::Dormant
        };

        Self {
            id: record.id,
            workspace_id: record.workspace_id,
            placement: record.placement,
            profile_id: record.profile_id,
            cwd: record.cwd,
            shell: record.shell,
            title: record.title,
            custom_title: record.custom_title,
            hibernated: record.hibernated,
            state,
            busy: false,
            uses_conpty: false,
            cols: 80,
            rows: 24,
            created_at_ms: record.created_at_ms,
            updated_at_ms: record.updated_at_ms,
        }
    }
}

impl TerminalSummary {
    pub fn is_workspace_tab(&self) -> bool {
        matches!(self.placement, TerminalPlacement::WorkspaceTab)
    }

    pub fn drawer_chat_id(&self) -> Option<&ChatId> {
        match &self.placement {
            TerminalPlacement::ChatDrawer { chat_id, .. } => Some(chat_id),
            TerminalPlacement::WorkspaceTab => None,
        }
    }

    pub fn is_drawer_open(&self) -> bool {
        matches!(
            self.placement,
            TerminalPlacement::ChatDrawer { open: true, .. }
        )
    }

    pub fn is_hibernated(&self) -> bool {
        self.hibernated || matches!(self.state, TerminalRuntimeState::Hibernated)
    }

    pub fn spawn_error(&self) -> Option<&str> {
        match &self.state {
            TerminalRuntimeState::SpawnFailed(err) => Some(err.as_str()),
            _ => None,
        }
    }

    pub fn is_busy_or_spawning(&self) -> bool {
        !self.is_hibernated() && (self.busy || self.state == TerminalRuntimeState::Spawning)
    }
}

/// Mixed sidebar tab reference within a workspace (Agent chat or standalone terminal).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum WorkspaceTabRef {
    Chat(ChatId),
    Terminal(TerminalId),
}

impl WorkspaceTabRef {
    pub fn order_key(&self) -> String {
        match self {
            Self::Chat(id) => chat_tab_order_key(id),
            Self::Terminal(id) => terminal_tab_order_key(id),
        }
    }

    pub fn parse_order_key(raw: &str) -> Self {
        if let Some(id) = raw.strip_prefix(TERMINAL_TAB_ORDER_PREFIX) {
            Self::Terminal(TerminalId::from(id.to_string()))
        } else {
            let id = raw.strip_prefix(CHAT_TAB_ORDER_PREFIX).unwrap_or(raw);
            Self::Chat(ChatId::from(id.to_string()))
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ActiveSurface {
    #[default]
    Workspace,
    Feed,
}

/// Live activity metadata aggregated per chat for Sidebar status indicators and the Task Feed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatActivitySummary {
    pub active_subagent_count: usize,
    pub active_background_task_count: usize,
    pub has_unread: bool,
    pub latest_preview: Option<String>,
    pub plan_completed: usize,
    pub plan_total: usize,
    pub active_plan_step: Option<String>,
    pub plan_artifact_title: Option<String>,
    pub plan_artifact_summary: Option<String>,
    pub plan_artifact_path: Option<String>,
    pub plan_artifact_awaiting_review: bool,
    pub pending_blocker_title: Option<String>,
    pub pending_blocker_detail: Option<String>,
    pub pending_permission_request_id: Option<String>,
    pub pending_approve_option_id: Option<String>,
    pub pending_deny_decision: Option<PermissionDecision>,
    pub changed_files: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatSummary {
    pub chat_id: ChatId,
    pub workspace_id: WorkspaceId,
    pub provider_id: ProviderId,
    pub provider_type: ProviderType,
    pub cwd: String,
    pub auto_title: String,
    pub title: String,
    /// An explicit title may have exactly the same text as the automatic title.
    pub has_custom_title: bool,
    pub phase: ChatPhase,
    pub hibernated: bool,
    pub pinned: bool,
    pub has_external_update: bool,
    pub activity: ChatActivitySummary,
    pub last_mode_id: Option<String>,
    pub last_model_id: Option<String>,
    pub last_thought_level: Option<String>,
    pub parent_chat_id: Option<ChatId>,
    pub forked_from_turn: Option<u32>,
    pub forked_from_item_id: Option<TranscriptItemId>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub last_activity_at_ms: Option<u64>,
    pub bot_id: Option<BotId>,
    /// `false` for freshly created local chats kept purely in memory until first persistence trigger.
    pub persisted: bool,
}

impl ChatSummary {
    /// Returns whether this conversation has recorded content/activity.
    pub fn has_content(&self) -> bool {
        self.last_activity_at_ms.is_some()
    }

    /// Classifies this chat into its canonical Task Feed bucket.
    pub fn feed_bucket(&self) -> ChatFeedBucket {
        classify_chat_feed_bucket(
            self.phase,
            self.hibernated,
            self.activity.pending_blocker_title.is_some(),
            self.activity.active_subagent_count,
            self.activity.active_background_task_count,
            self.activity.plan_artifact_awaiting_review,
            self.activity.has_unread,
        )
    }

    /// Reconstructs the initial SQLite `ChatRecord` for an unpersisted local main chat.
    pub fn to_local_chat_record(&self) -> ChatRecord {
        ChatRecord {
            chat_id: self.chat_id.clone(),
            workspace_id: self.workspace_id.clone(),
            provider_id: Some(self.provider_id.clone()),
            provider_type: self.provider_type,
            external_chat_id: ExternalChatId::from(format!("local-{}", self.chat_id.as_str())),
            cwd: self.cwd.clone(),
            title: self.auto_title.clone(),
            custom_title: self.has_custom_title.then(|| self.title.clone()),
            lifecycle: ChatLifecycle::Open,
            hibernated: self.hibernated,
            pinned: self.pinned,
            chat_type: ChatType::Main,
            parent_chat_id: self.parent_chat_id.clone(),
            forked_from_turn: self.forked_from_turn,
            forked_from_item_id: self.forked_from_item_id.clone(),
            pending_handoff_text: None,
            tab_order: self.created_at_ms as i64,
            last_mode_id: self.last_mode_id.clone(),
            last_model_id: self.last_model_id.clone(),
            last_thought_level: self.last_thought_level.clone(),
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta {
                bot_session: self.bot_id.clone().map(|bot_id| BotSessionMeta {
                    bot_id,
                    mode: BotSessionMode::Normal,
                    is_home_chat: false,
                    automation_id: None,
                    automation_run_id: None,
                }),
                ..ChatBackendMeta::default()
            },
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
            last_activity_at_ms: self.last_activity_at_ms,
            archived_at_ms: None,
        }
    }
}

impl From<ChatRecord> for ChatSummary {
    fn from(record: ChatRecord) -> Self {
        let title = record.effective_title().to_string();

        let bot_id = record
            .backend_meta
            .bot_session
            .as_ref()
            .map(|session| session.bot_id.clone());

        Self {
            chat_id: record.chat_id,
            workspace_id: record.workspace_id,
            provider_id: record
                .provider_id
                .unwrap_or_else(|| ProviderId::from(record.provider_type.as_str())),
            provider_type: record.provider_type,
            cwd: record.cwd,
            auto_title: record.title,
            title,
            has_custom_title: record
                .custom_title
                .is_some_and(|title| !title.trim().is_empty()),
            phase: ChatPhase::Idle,
            hibernated: record.hibernated,
            pinned: record.pinned,
            has_external_update: false,
            activity: ChatActivitySummary::default(),
            last_mode_id: record.last_mode_id,
            last_model_id: record.last_model_id,
            last_thought_level: record.last_thought_level,
            parent_chat_id: record.parent_chat_id,
            forked_from_turn: record.forked_from_turn,
            forked_from_item_id: record.forked_from_item_id,
            created_at_ms: record.created_at_ms,
            updated_at_ms: record.updated_at_ms,
            last_activity_at_ms: record.last_activity_at_ms,
            bot_id,
            persisted: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavTarget {
    pub surface: ActiveSurface,
    pub workspace_id: Option<WorkspaceId>,
    pub chat_id: Option<ChatId>,
    pub terminal_id: Option<TerminalId>,
}

/// Bounded browser-style back/forward stack for workspace and chat navigation.
#[derive(Clone, Debug, Default)]
pub struct NavHistory {
    entries: Vec<NavTarget>,
    cursor: usize,
}

impl NavHistory {
    pub fn new(initial: NavTarget) -> Self {
        Self {
            entries: vec![initial],
            cursor: 0,
        }
    }

    pub fn current(&self) -> Option<&NavTarget> {
        self.entries.get(self.cursor)
    }

    pub fn can_go_back(&self) -> bool {
        self.cursor > 0
    }

    pub fn can_go_forward(&self) -> bool {
        self.cursor + 1 < self.entries.len()
    }

    pub fn push(&mut self, target: NavTarget) {
        if self.current() == Some(&target) {
            return;
        }
        if self.cursor + 1 < self.entries.len() {
            self.entries.truncate(self.cursor + 1);
        }

        self.entries.push(target);

        if self.entries.len() > MAX_NAV_HISTORY {
            let overflow = self.entries.len() - MAX_NAV_HISTORY;
            self.entries.drain(0..overflow);
        }

        self.cursor = self.entries.len().saturating_sub(1);
    }

    pub fn go_back(&mut self) -> Option<NavTarget> {
        if !self.can_go_back() {
            return None;
        }
        self.cursor -= 1;
        self.current().cloned()
    }

    pub fn go_forward(&mut self) -> Option<NavTarget> {
        if !self.can_go_forward() {
            return None;
        }
        self.cursor += 1;
        self.current().cloned()
    }

    pub fn remove_chat(&mut self, chat_id: &ChatId) {
        self.retain_entries(|entry| entry.chat_id.as_ref() != Some(chat_id));
    }

    pub fn remove_terminal(&mut self, terminal_id: &TerminalId) {
        self.retain_entries(|entry| entry.terminal_id.as_ref() != Some(terminal_id));
    }

    pub fn replace_chat(&mut self, old_chat_id: &ChatId, new_chat_id: &ChatId) {
        for entry in &mut self.entries {
            if entry.chat_id.as_ref() == Some(old_chat_id) {
                entry.chat_id = Some(new_chat_id.clone());
            }
        }
    }

    pub fn remove_workspace(&mut self, workspace_id: &WorkspaceId) {
        self.retain_entries(|entry| entry.workspace_id.as_ref() != Some(workspace_id));
    }

    fn retain_entries(&mut self, mut predicate: impl FnMut(&NavTarget) -> bool) {
        let mut next_entries = Vec::with_capacity(self.entries.len());
        let mut next_cursor = 0usize;

        for (idx, entry) in self.entries.drain(..).enumerate() {
            if !predicate(&entry) {
                continue;
            }
            if next_entries.last() == Some(&entry) {
                continue;
            }
            if idx <= self.cursor {
                next_cursor = next_entries.len();
            }

            next_entries.push(entry);
        }

        self.entries = next_entries;
        self.cursor = next_cursor.min(self.entries.len().saturating_sub(1));
    }
}

/// Bounded LRU tracking cached background chat views (`MAX_CACHED_BACKGROUND_VIEWS = 5`).
#[derive(Clone, Debug)]
pub struct BackgroundViewLru {
    max_entries: usize,
    order: VecDeque<ChatId>,
}

impl Default for BackgroundViewLru {
    fn default() -> Self {
        Self::new(MAX_CACHED_BACKGROUND_VIEWS)
    }
}

impl BackgroundViewLru {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            order: VecDeque::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    pub fn contains(&self, chat_id: &ChatId) -> bool {
        self.order.iter().any(|existing| existing == chat_id)
    }

    /// Marks `chat_id` as most recently used and returns an evicted `ChatId` if capacity is exceeded.
    pub fn touch(&mut self, chat_id: ChatId) -> Option<ChatId> {
        self.remove(&chat_id);
        self.order.push_back(chat_id);

        if self.order.len() > self.max_entries {
            self.order.pop_front()
        } else {
            None
        }
    }

    pub fn remove(&mut self, chat_id: &ChatId) -> bool {
        let before = self.order.len();
        self.order.retain(|existing| existing != chat_id);
        self.order.len() != before
    }
}

/// Resolved index into `chats` or `terminals` for a workspace's ordered sidebar tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedTabSlot {
    Chat(usize),
    Terminal(usize),
}

/// Resolves mixed Chat + standalone Terminal tabs for `workspace_id` into slice indices without
/// hashing or cloning tab IDs.
pub fn resolve_workspace_tab_slots(
    workspace_id: &WorkspaceId,
    tab_order: &BTreeMap<WorkspaceId, Vec<String>>,
    chats: &[ChatSummary],
    terminals: &[TerminalSummary],
) -> Vec<ResolvedTabSlot> {
    let mut ordered = Vec::new();
    let mut seen_chats = vec![false; chats.len()];
    let mut seen_terms = vec![false; terminals.len()];

    if let Some(entries) = tab_order.get(workspace_id) {
        for raw in entries {
            match WorkspaceTabRef::parse_order_key(raw) {
                WorkspaceTabRef::Chat(id) => {
                    if let Some(idx) = chats
                        .iter()
                        .position(|c| &c.workspace_id == workspace_id && c.chat_id == id)
                        && !seen_chats[idx]
                    {
                        seen_chats[idx] = true;
                        ordered.push(ResolvedTabSlot::Chat(idx));
                    }
                }
                WorkspaceTabRef::Terminal(id) => {
                    if let Some(idx) = terminals.iter().position(|t| {
                        &t.workspace_id == workspace_id && t.is_workspace_tab() && t.id == id
                    }) && !seen_terms[idx]
                    {
                        seen_terms[idx] = true;
                        ordered.push(ResolvedTabSlot::Terminal(idx));
                    }
                }
            }
        }
    }

    for (idx, chat) in chats.iter().enumerate() {
        if &chat.workspace_id == workspace_id && !seen_chats[idx] {
            seen_chats[idx] = true;
            ordered.push(ResolvedTabSlot::Chat(idx));
        }
    }

    for (idx, term) in terminals.iter().enumerate() {
        if &term.workspace_id == workspace_id && term.is_workspace_tab() && !seen_terms[idx] {
            seen_terms[idx] = true;
            ordered.push(ResolvedTabSlot::Terminal(idx));
        }
    }

    if ordered
        .iter()
        .any(|slot| matches!(slot, ResolvedTabSlot::Chat(idx) if chats[*idx].pinned))
    {
        partition_pinned_first(&mut ordered, |slot| match slot {
            ResolvedTabSlot::Chat(idx) => chats[*idx].pinned,
            ResolvedTabSlot::Terminal(_) => false,
        });
    }

    ordered
}

/// Resolved workspace and optional active tab returned by [`resolve_fallback_active_target`],
/// pairing the workspace ID with any selected tab so workspace and tab selection stay aligned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FallbackActiveTarget {
    Workspace(WorkspaceId),
    Chat(WorkspaceId, ChatId),
    Terminal(WorkspaceId, TerminalId),
}

impl FallbackActiveTarget {
    pub fn workspace_id(&self) -> &WorkspaceId {
        match self {
            Self::Workspace(ws) | Self::Chat(ws, _) | Self::Terminal(ws, _) => ws,
        }
    }

    pub fn chat_id(&self) -> Option<&ChatId> {
        match self {
            Self::Chat(_, id) => Some(id),
            Self::Workspace(_) | Self::Terminal(_, _) => None,
        }
    }

    pub fn terminal_id(&self) -> Option<&TerminalId> {
        match self {
            Self::Terminal(_, id) => Some(id),
            Self::Workspace(_) | Self::Chat(_, _) => None,
        }
    }
}

fn first_tab_target_for_workspace(
    workspace_id: &WorkspaceId,
    tab_order: &BTreeMap<WorkspaceId, Vec<String>>,
    chats: &[ChatSummary],
    terminals: &[TerminalSummary],
) -> Option<FallbackActiveTarget> {
    let first = resolve_workspace_tabs(workspace_id, tab_order, chats, terminals)
        .into_iter()
        .next()?;

    match first {
        WorkspaceTabRef::Chat(chat_id) => {
            Some(FallbackActiveTarget::Chat(workspace_id.clone(), chat_id))
        }
        WorkspaceTabRef::Terminal(terminal_id) => Some(FallbackActiveTarget::Terminal(
            workspace_id.clone(),
            terminal_id,
        )),
    }
}

/// Resolves a synchronized fallback active target across workspaces, chats, and standalone
/// terminals while honoring per-workspace tab order.
///
/// Resolution order:
/// 1. First tab (chat or standalone terminal) in `preferred_workspace`, when provided.
/// 2. First tab in the first workspace in `workspaces` that has any tab.
/// 3. `preferred_workspace` as an empty workspace when it exists in `workspaces` or
///    `extra_valid_workspaces`.
/// 4. First workspace in `workspaces` as an empty workspace.
pub fn resolve_fallback_active_target(
    preferred_workspace: Option<&WorkspaceId>,
    workspaces: &[WorkspaceConfig],
    extra_valid_workspaces: &[WorkspaceConfig],
    tab_order: &BTreeMap<WorkspaceId, Vec<String>>,
    chats: &[ChatSummary],
    terminals: &[TerminalSummary],
) -> Option<FallbackActiveTarget> {
    if let Some(ws_id) = preferred_workspace
        && let Some(target) = first_tab_target_for_workspace(ws_id, tab_order, chats, terminals)
    {
        return Some(target);
    }

    for ws in workspaces {
        if let Some(target) = first_tab_target_for_workspace(&ws.id, tab_order, chats, terminals) {
            return Some(target);
        }
    }

    if let Some(ws_id) = preferred_workspace
        && workspaces
            .iter()
            .chain(extra_valid_workspaces)
            .any(|ws| &ws.id == ws_id)
    {
        return Some(FallbackActiveTarget::Workspace(ws_id.clone()));
    }

    workspaces
        .first()
        .map(|ws| FallbackActiveTarget::Workspace(ws.id.clone()))
}

pub fn resolve_workspace_tabs(
    workspace_id: &WorkspaceId,
    tab_order: &BTreeMap<WorkspaceId, Vec<String>>,
    chats: &[ChatSummary],
    terminals: &[TerminalSummary],
) -> Vec<WorkspaceTabRef> {
    resolve_workspace_tab_slots(workspace_id, tab_order, chats, terminals)
        .into_iter()
        .map(|slot| match slot {
            ResolvedTabSlot::Chat(idx) => WorkspaceTabRef::Chat(chats[idx].chat_id.clone()),
            ResolvedTabSlot::Terminal(idx) => WorkspaceTabRef::Terminal(terminals[idx].id.clone()),
        })
        .collect()
}

pub fn count_closable_workspace_tabs(
    workspace_id: &WorkspaceId,
    chats: &[ChatSummary],
    terminals: &[TerminalSummary],
) -> usize {
    let unpinned_chats = chats
        .iter()
        .filter(|chat| &chat.workspace_id == workspace_id && !chat.pinned)
        .count();

    unpinned_chats
        + terminals
            .iter()
            .filter(|term| &term.workspace_id == workspace_id && term.is_workspace_tab())
            .count()
}

pub fn count_hibernatable_workspace_tabs(
    workspace_id: &WorkspaceId,
    chats: &[ChatSummary],
    terminals: &[TerminalSummary],
) -> usize {
    let awake_chats = chats
        .iter()
        .filter(|chat| &chat.workspace_id == workspace_id && !chat.hibernated)
        .count();

    awake_chats
        + terminals
            .iter()
            .filter(|term| {
                &term.workspace_id == workspace_id
                    && term.is_workspace_tab()
                    && !term.is_hibernated()
            })
            .count()
}

pub fn is_chat_busy(chat: &ChatSummary) -> bool {
    !chat.hibernated && chat.phase.is_working()
}

/// Aggregated Task Feed badge counts derived from canonical [`ChatFeedBucket`] membership.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FeedBadgeCounts {
    pub needs_you: usize,
    pub unread: usize,
}

impl FeedBadgeCounts {
    /// Counts `NeedsYou` and `Unread` buckets across `chats` without double-counting chats in
    /// `NeedsYou` or `Working` that also have `has_unread = true`.
    pub fn from_chats<'a>(chats: impl IntoIterator<Item = &'a ChatSummary>) -> Self {
        let mut counts = Self::default();

        for chat in chats {
            match chat.feed_bucket() {
                ChatFeedBucket::NeedsYou => counts.needs_you += 1,
                ChatFeedBucket::Unread => counts.unread += 1,
                ChatFeedBucket::Working | ChatFeedBucket::Earlier => {}
            }
        }

        counts
    }
}

/// Desktop OS notification category emitted for background chat activity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DesktopNotificationKind {
    TurnComplete,
    ApprovalNeeded,
}

/// Host-level chat signal evaluated for desktop unread markers and OS notifications.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DesktopAttentionTrigger {
    TurnFinished,
    TurnFailed,
    ApprovalNeeded,
    QuestionAsked,
    ArtifactReviewNeeded,
    TurnSettled(TurnOutcome),
}

/// Inputs to [`evaluate_desktop_attention`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesktopAttentionInput {
    pub trigger: DesktopAttentionTrigger,
    pub is_foreground_chat: bool,
    pub notify_on_turn_complete: bool,
    pub notify_on_approval: bool,
}

/// Unread and desktop notification decision produced by [`evaluate_desktop_attention`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DesktopAttentionDecision {
    pub mark_unread: bool,
    pub desktop_notification: Option<DesktopNotificationKind>,
}

/// Pure policy mapping a host-level chat event onto desktop unread state and OS notification
/// emission.
pub fn evaluate_desktop_attention(input: DesktopAttentionInput) -> DesktopAttentionDecision {
    if input.is_foreground_chat {
        return DesktopAttentionDecision::default();
    }

    match input.trigger {
        DesktopAttentionTrigger::ApprovalNeeded
        | DesktopAttentionTrigger::QuestionAsked
        | DesktopAttentionTrigger::ArtifactReviewNeeded => DesktopAttentionDecision {
            mark_unread: false,
            desktop_notification: input
                .notify_on_approval
                .then_some(DesktopNotificationKind::ApprovalNeeded),
        },
        DesktopAttentionTrigger::TurnFinished
        | DesktopAttentionTrigger::TurnFailed
        | DesktopAttentionTrigger::TurnSettled(TurnOutcome::Completed | TurnOutcome::Error) => {
            DesktopAttentionDecision {
                mark_unread: true,
                desktop_notification: input
                    .notify_on_turn_complete
                    .then_some(DesktopNotificationKind::TurnComplete),
            }
        }
        DesktopAttentionTrigger::TurnSettled(TurnOutcome::Cancelled) => {
            DesktopAttentionDecision::default()
        }
    }
}

pub fn chat_tab_order_key(chat_id: &ChatId) -> String {
    format!("{CHAT_TAB_ORDER_PREFIX}{}", chat_id.as_str())
}

pub fn terminal_tab_order_key(terminal_id: &TerminalId) -> String {
    format!("{TERMINAL_TAB_ORDER_PREFIX}{}", terminal_id.as_str())
}

pub fn parse_chat_tab_order_key(raw: &str) -> Option<&str> {
    if raw.starts_with(TERMINAL_TAB_ORDER_PREFIX) {
        return None;
    }
    Some(raw.strip_prefix(CHAT_TAB_ORDER_PREFIX).unwrap_or(raw))
}

pub fn clamp_terminal_drawer_height(height: u32) -> u32 {
    if height == 0 {
        return DEFAULT_TERMINAL_DRAWER_HEIGHT;
    }
    height.clamp(MIN_TERMINAL_DRAWER_HEIGHT, MAX_TERMINAL_DRAWER_HEIGHT)
}

pub fn partition_pinned_first<T>(items: &mut [T], is_pinned: impl Fn(&T) -> bool) {
    items.sort_by_key(|item| !is_pinned(item));
}

pub fn apply_workspace_tab_order(
    chats: &mut [ChatSummary],
    terminals: &[TerminalSummary],
    workspaces: &[WorkspaceConfig],
    workspace_tab_order: &mut BTreeMap<WorkspaceId, Vec<String>>,
) {
    let valid_workspaces: HashSet<&WorkspaceId> = workspaces.iter().map(|ws| &ws.id).collect();
    workspace_tab_order.retain(|ws_id, _| valid_workspaces.contains(ws_id));

    for ws in workspaces {
        let slot_indices: Vec<usize> = chats
            .iter()
            .enumerate()
            .filter_map(|(idx, chat)| (chat.workspace_id == ws.id).then_some(idx))
            .collect();

        let ws_term_keys: Vec<String> = terminals
            .iter()
            .filter(|term| term.workspace_id == ws.id && term.is_workspace_tab())
            .map(|term| terminal_tab_order_key(&term.id))
            .collect();

        let ws_chat_keys: Vec<String> = slot_indices
            .iter()
            .map(|&idx| chat_tab_order_key(&chats[idx].chat_id))
            .collect();

        if slot_indices.is_empty() && ws_term_keys.is_empty() {
            workspace_tab_order.remove(&ws.id);
            continue;
        }

        let pinned_chat_key_strings: Vec<String> = slot_indices
            .iter()
            .filter(|&&idx| chats[idx].pinned)
            .map(|&idx| chat_tab_order_key(&chats[idx].chat_id))
            .collect();
        let pinned_chat_keys: HashSet<&str> =
            pinned_chat_key_strings.iter().map(String::as_str).collect();
        let mut ws_chats: Vec<ChatSummary> =
            slot_indices.iter().map(|&idx| chats[idx].clone()).collect();

        if let Some(saved_order) = workspace_tab_order.get(&ws.id).cloned() {
            let valid_set: HashSet<&str> = ws_chat_keys
                .iter()
                .chain(ws_term_keys.iter())
                .map(String::as_str)
                .collect();
            let mut normalized = Vec::with_capacity(valid_set.len());
            let mut seen = HashSet::new();

            for entry in saved_order {
                let key = match WorkspaceTabRef::parse_order_key(&entry) {
                    WorkspaceTabRef::Chat(id) => chat_tab_order_key(&id),
                    WorkspaceTabRef::Terminal(id) => terminal_tab_order_key(&id),
                };

                if valid_set.contains(key.as_str()) && seen.insert(key.clone()) {
                    normalized.push(key);
                }
            }

            for key in ws_chat_keys.into_iter().chain(ws_term_keys) {
                if seen.insert(key.clone()) {
                    normalized.push(key);
                }
            }

            if !pinned_chat_keys.is_empty() {
                partition_pinned_first(&mut normalized, |key| {
                    pinned_chat_keys.contains(key.as_str())
                });
            }

            let mut reordered = Vec::with_capacity(ws_chats.len());
            let mut used = vec![false; ws_chats.len()];

            for entry in &normalized {
                let Some(target_chat_id) = parse_chat_tab_order_key(entry) else {
                    continue;
                };

                if let Some(pos) = ws_chats
                    .iter()
                    .enumerate()
                    .position(|(i, chat)| !used[i] && chat.chat_id.as_str() == target_chat_id)
                {
                    used[pos] = true;
                    reordered.push(ws_chats[pos].clone());
                }
            }

            for (i, chat) in ws_chats.into_iter().enumerate() {
                if !used[i] {
                    reordered.push(chat);
                }
            }

            ws_chats = reordered;
            workspace_tab_order.insert(ws.id.clone(), normalized);
        } else if !pinned_chat_keys.is_empty() {
            partition_pinned_first(&mut ws_chats, |chat| chat.pinned);
        }

        for (slot_idx, chat) in slot_indices.into_iter().zip(ws_chats) {
            chats[slot_idx] = chat;
        }
    }
}

pub fn clamp_sidebar_width(width: f32) -> f32 {
    if !width.is_finite() {
        return SIDEBAR_DEFAULT_WIDTH;
    }
    width.clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH)
}

/// Dynamic split bounds for the workspace main column and auxiliary right panel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RightPanelSplitBounds {
    pub split_available: f32,
    pub min_width: f32,
    pub max_width: f32,
    pub default_width: f32,
}

/// Active sizing specification for the auxiliary right panel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RightPanelSizing {
    /// Fraction of `split_available` (`0.05..=0.95`), dynamically clamped by min widths.
    Ratio(f32),
    /// Legacy persisted pixel width loaded from older `desktop_ui` state before ratio
    /// persistence existed; promoted to [`Self::Ratio`] on the next user resize/reset.
    LegacyPixels(f32),
}

impl RightPanelSizing {
    /// Resolves the rendered width in pixels against `bounds`, preserving minimum widths on
    /// both the main conversation column and the auxiliary right panel.
    pub fn resolve_width(self, bounds: RightPanelSplitBounds) -> f32 {
        let raw = match self {
            Self::Ratio(ratio) => bounds.split_available * clamp_right_panel_ratio(ratio),
            Self::LegacyPixels(width) => {
                if width.is_finite() {
                    width
                } else {
                    RIGHT_PANEL_DEFAULT_WIDTH
                }
            }
        };

        raw.clamp(bounds.min_width, bounds.max_width)
    }

    /// Returns whether two sizing values are indistinguishable for UI redraw deduplication.
    pub fn approx_eq(self, other: Self) -> bool {
        match (self, other) {
            (Self::Ratio(a), Self::Ratio(b)) => (a - b).abs() < 0.0001,
            (Self::LegacyPixels(a), Self::LegacyPixels(b)) => (a - b).abs() < 0.5,
            _ => false,
        }
    }

    pub fn ratio(self) -> Option<f32> {
        match self {
            Self::Ratio(ratio) => Some(ratio),
            Self::LegacyPixels(_) => None,
        }
    }
}

pub fn clamp_right_panel_ratio(ratio: f32) -> f32 {
    if !ratio.is_finite() {
        return RIGHT_PANEL_DEFAULT_RATIO;
    }
    ratio.clamp(RIGHT_PANEL_MIN_RATIO, RIGHT_PANEL_MAX_RATIO)
}

pub fn right_panel_ratio_to_bps(ratio: f32) -> u16 {
    let scaled = (clamp_right_panel_ratio(ratio) * RIGHT_PANEL_RATIO_BPS_SCALE).round() as u16;
    scaled.clamp(
        PERSISTED_RIGHT_PANEL_MIN_RATIO_BPS,
        PERSISTED_RIGHT_PANEL_MAX_RATIO_BPS,
    )
}

pub fn right_panel_bps_to_ratio(bps: u16) -> f32 {
    let clamped = bps.clamp(
        PERSISTED_RIGHT_PANEL_MIN_RATIO_BPS,
        PERSISTED_RIGHT_PANEL_MAX_RATIO_BPS,
    );
    clamp_right_panel_ratio(f32::from(clamped) / RIGHT_PANEL_RATIO_BPS_SCALE)
}

/// Resolves initial right-panel sizing from persisted `DesktopUiState`, migrating custom legacy
/// pixel widths while letting default installations use [`RIGHT_PANEL_DEFAULT_RATIO`].
pub fn hydrate_right_panel_sizing(
    persisted_ratio_bps: Option<u16>,
    legacy_width_px: u32,
) -> RightPanelSizing {
    if let Some(bps) = persisted_ratio_bps {
        return RightPanelSizing::Ratio(right_panel_bps_to_ratio(bps));
    }
    if legacy_width_px != PERSISTED_RIGHT_PANEL_DEFAULT_WIDTH {
        return RightPanelSizing::LegacyPixels((legacy_width_px as f32).max(RIGHT_PANEL_MIN_WIDTH));
    }

    RightPanelSizing::Ratio(RIGHT_PANEL_DEFAULT_RATIO)
}

/// Computes dynamic split limits from `workspace_width` (window width minus any open left
/// sidebar and its divider).
pub fn resolve_right_panel_split_bounds(
    workspace_width: f32,
    split_thickness: f32,
    outer_right_margin: f32,
) -> RightPanelSplitBounds {
    let split_available = (workspace_width - split_thickness - outer_right_margin).max(0.0);
    let min_width = RIGHT_PANEL_MIN_WIDTH;
    let max_width = (split_available - MAIN_COLUMN_MIN_WIDTH).max(min_width);
    let default_width = (split_available * RIGHT_PANEL_DEFAULT_RATIO).clamp(min_width, max_width);

    RightPanelSplitBounds {
        split_available,
        min_width,
        max_width,
        default_width,
    }
}

/// Coarse display bucket for [`format_relative_time`] (`now`, `5m`, `2h`, `3d`).
/// Comparing buckets instead of raw millisecond timestamps lets views skip redraws when
/// activity updates stay inside the same displayed label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelativeTimeBucket {
    Now,
    Minutes(u64),
    Hours(u64),
    Days(u64),
}

/// Computes the displayed relative-time bucket for `updated_at_ms` at `current_ms`.
pub fn relative_time_bucket(updated_at_ms: u64, current_ms: u64) -> RelativeTimeBucket {
    let elapsed_secs = current_ms.saturating_sub(updated_at_ms) / 1000;

    if elapsed_secs < 60 {
        RelativeTimeBucket::Now
    } else if elapsed_secs < 3600 {
        RelativeTimeBucket::Minutes(elapsed_secs / 60)
    } else if elapsed_secs < 86_400 {
        RelativeTimeBucket::Hours(elapsed_secs / 3600)
    } else {
        RelativeTimeBucket::Days(elapsed_secs / 86_400)
    }
}

/// Formats a compact muted timestamp for sidebar rows (`now`, `5m`, `2h`, `3d`).
pub fn format_relative_time(updated_at_ms: u64, current_ms: u64) -> String {
    match relative_time_bucket(updated_at_ms, current_ms) {
        RelativeTimeBucket::Now => "now".to_string(),
        RelativeTimeBucket::Minutes(mins) => format!("{mins}m"),
        RelativeTimeBucket::Hours(hours) => format!("{hours}h"),
        RelativeTimeBucket::Days(days) => format!("{days}d"),
    }
}

/// Returns the delay in milliseconds until `format_relative_time(updated_at_ms, current_ms)`
/// advances to its next bucket (`now -> 1m -> ... -> 1h -> ... -> 1d`).
pub fn next_relative_time_refresh_delay_ms(updated_at_ms: u64, current_ms: u64) -> u64 {
    const MINUTE_MS: u64 = 60_000;
    const HOUR_MS: u64 = 3_600_000;
    const DAY_MS: u64 = 86_400_000;
    const SAFETY_BUFFER_MS: u64 = 250;

    let elapsed_ms = current_ms.saturating_sub(updated_at_ms);

    let remaining_ms = if elapsed_ms < MINUTE_MS {
        MINUTE_MS - elapsed_ms
    } else if elapsed_ms < HOUR_MS {
        MINUTE_MS - (elapsed_ms % MINUTE_MS)
    } else if elapsed_ms < DAY_MS {
        HOUR_MS - (elapsed_ms % HOUR_MS)
    } else {
        DAY_MS - (elapsed_ms % DAY_MS)
    };

    remaining_ms.saturating_add(SAFETY_BUFFER_MS).max(1_000)
}

/// Computes the stream patch coalescing interval in milliseconds for a display refresh rate and
/// configured frame rate cap.
pub fn publisher_coalesce_ms_for_display(
    limit: FrameRateLimit,
    display_refresh_interval: Option<Duration>,
) -> u64 {
    match limit {
        FrameRateLimit::Vsync => display_refresh_interval
            .map_or(16, |interval| interval.as_millis() as u64)
            .clamp(4, 16),
        FrameRateLimit::Fps144 => 6,
        FrameRateLimit::Fps120 => 8,
        FrameRateLimit::Fps60 => 16,
        FrameRateLimit::Fps30 => 33,
    }
}

/// Returns the effective stream patch coalescing interval, relaxing to
/// [`HIDDEN_PUBLISHER_COALESCE_MS`] while the window is hidden.
pub fn effective_coalesce_ms(
    limit: FrameRateLimit,
    window_visible: bool,
    display_refresh_interval: Option<Duration>,
) -> u64 {
    if !window_visible {
        HIDDEN_PUBLISHER_COALESCE_MS
    } else {
        publisher_coalesce_ms_for_display(limit, display_refresh_interval)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopUiState {
    pub sidebar_collapsed: bool,
    pub sidebar_width: u32,
    #[serde(default)]
    pub collapsed_workspace_ids: Vec<WorkspaceId>,
    #[serde(default)]
    pub workspace_tab_order: BTreeMap<WorkspaceId, Vec<String>>,
    pub active_workspace_id: Option<WorkspaceId>,
    #[serde(rename = "activeSessionId")]
    pub active_chat_id: Option<ChatId>,
    #[serde(default)]
    pub active_terminal_id: Option<TerminalId>,
    #[serde(default = "default_terminal_drawer_height")]
    pub terminal_drawer_height: u32,
    #[serde(default = "default_right_panel_width")]
    pub right_panel_width: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_panel_width_bps: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_bounds: Option<PersistedWindowBounds>,
    #[serde(default)]
    pub onboarding_completed: bool,
}

impl Default for DesktopUiState {
    fn default() -> Self {
        Self {
            sidebar_collapsed: false,
            sidebar_width: PERSISTED_SIDEBAR_DEFAULT_WIDTH,
            collapsed_workspace_ids: Vec::new(),
            workspace_tab_order: BTreeMap::new(),
            active_workspace_id: None,
            active_chat_id: None,
            active_terminal_id: None,
            terminal_drawer_height: DEFAULT_TERMINAL_DRAWER_HEIGHT,
            right_panel_width: PERSISTED_RIGHT_PANEL_DEFAULT_WIDTH,
            right_panel_width_bps: None,
            window_bounds: None,
            onboarding_completed: false,
        }
    }
}

define_patch! {
    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct DesktopUiStatePatch for DesktopUiState {
        pub sidebar_collapsed: opt bool,
        pub sidebar_width: opt u32 => |value: u32| {
            value.clamp(PERSISTED_SIDEBAR_MIN_WIDTH, PERSISTED_SIDEBAR_MAX_WIDTH)
        },
        pub collapsed_workspace_ids: opt Vec<WorkspaceId>,
        pub workspace_tab_order: opt BTreeMap<WorkspaceId, Vec<String>>,
        pub active_workspace_id: field WorkspaceId,
        #[serde(rename = "activeSessionId")]
        pub active_chat_id: field ChatId,
        pub active_terminal_id: field TerminalId,
        pub terminal_drawer_height: opt u32 => |value: u32| {
            value.clamp(MIN_TERMINAL_DRAWER_HEIGHT, MAX_TERMINAL_DRAWER_HEIGHT)
        },
        pub right_panel_width: opt u32 => |value: u32| {
            value.max(PERSISTED_RIGHT_PANEL_MIN_WIDTH)
        },
        pub right_panel_width_bps: opt u16 => |value: u16| {
            Some(value.clamp(
                PERSISTED_RIGHT_PANEL_MIN_RATIO_BPS,
                PERSISTED_RIGHT_PANEL_MAX_RATIO_BPS,
            ))
        },
        pub window_bounds: field PersistedWindowBounds,
        pub onboarding_completed: opt bool,
    }
}

fn default_terminal_drawer_height() -> u32 {
    DEFAULT_TERMINAL_DRAWER_HEIGHT
}

fn default_right_panel_width() -> u32 {
    PERSISTED_RIGHT_PANEL_DEFAULT_WIDTH
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedAppState {
    pub preferences: AppPreferences,
    pub desktop_ui: DesktopUiState,
    pub drafts: BTreeMap<ChatId, StoredComposerDraft>,
}

pub fn normalize_workspace_path_key(raw: &str) -> String {
    normalize_path_for_compare(raw)
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ChatId, WorkspaceId};

    use super::{
        ActiveSurface, BackgroundViewLru, DesktopUiState, DesktopUiStatePatch,
        MAIN_COLUMN_MIN_WIDTH, NavHistory, NavTarget, RIGHT_PANEL_DEFAULT_RATIO,
        RIGHT_PANEL_MIN_WIDTH, RightPanelSizing, format_relative_time, hydrate_right_panel_sizing,
        next_relative_time_refresh_delay_ms, resolve_right_panel_split_bounds,
        right_panel_bps_to_ratio, right_panel_ratio_to_bps,
    };

    #[test]
    fn desktop_ui_onboarding_completed_defaults_false_and_patches() {
        let mut ui = DesktopUiState::default();
        assert!(!ui.onboarding_completed);
        ui.apply_patch(DesktopUiStatePatch {
            onboarding_completed: Some(true),
            ..DesktopUiStatePatch::default()
        });
        assert!(ui.onboarding_completed);

        let mut legacy_json =
            serde_json::to_value(DesktopUiState::default()).expect("serialize desktop ui");
        legacy_json
            .as_object_mut()
            .expect("desktop ui object")
            .remove("onboardingCompleted");
        let legacy: DesktopUiState =
            serde_json::from_value(legacy_json).expect("deserialize legacy desktop ui");
        assert!(!legacy.onboarding_completed);
    }

    #[test]
    fn right_panel_split_bounds_preserve_min_widths() {
        let wide = resolve_right_panel_split_bounds(2314.0, 8.0, 8.0);
        assert!((wide.split_available - 2298.0).abs() < 0.01);
        assert!((wide.min_width - RIGHT_PANEL_MIN_WIDTH).abs() < 0.01);
        assert!((wide.max_width - (2298.0 - MAIN_COLUMN_MIN_WIDTH)).abs() < 0.01);

        let at_75 = RightPanelSizing::Ratio(0.75).resolve_width(wide);
        assert!((at_75 - 2298.0 * 0.75).abs() < 0.5);
        assert!(wide.split_available - at_75 >= MAIN_COLUMN_MIN_WIDTH);

        assert_eq!(
            RightPanelSizing::Ratio(0.95).resolve_width(wide),
            wide.max_width
        );
        assert_eq!(
            RightPanelSizing::Ratio(0.05).resolve_width(wide),
            wide.min_width
        );

        let narrow = resolve_right_panel_split_bounds(474.0, 8.0, 8.0);
        assert_eq!(narrow.max_width, narrow.min_width);
        assert_eq!(
            RightPanelSizing::Ratio(0.80).resolve_width(narrow),
            RIGHT_PANEL_MIN_WIDTH
        );
    }

    #[test]
    fn desktop_ui_right_panel_ratio_persists_and_migrates_legacy_width() {
        assert_eq!(
            hydrate_right_panel_sizing(None, 420),
            RightPanelSizing::Ratio(RIGHT_PANEL_DEFAULT_RATIO)
        );
        assert_eq!(
            hydrate_right_panel_sizing(None, 640),
            RightPanelSizing::LegacyPixels(640.0)
        );

        let mut ui = DesktopUiState::default();

        ui.apply_patch(DesktopUiStatePatch {
            right_panel_width: Some(1520),
            right_panel_width_bps: Some(right_panel_ratio_to_bps(0.76)),
            ..DesktopUiStatePatch::default()
        });

        assert_eq!(ui.right_panel_width, 1520);
        assert_eq!(ui.right_panel_width_bps, Some(7600));
        assert_eq!(
            hydrate_right_panel_sizing(ui.right_panel_width_bps, ui.right_panel_width),
            RightPanelSizing::Ratio(right_panel_bps_to_ratio(7600))
        );
    }

    #[test]
    fn nav_history_tracks_back_forward_and_prunes_removed_chats() {
        let t1 = NavTarget {
            surface: ActiveSurface::Workspace,
            workspace_id: Some(WorkspaceId::from("ws-1")),
            chat_id: Some(ChatId::from("c-1")),
            terminal_id: None,
        };

        let t2 = NavTarget {
            surface: ActiveSurface::Workspace,
            workspace_id: Some(WorkspaceId::from("ws-1")),
            chat_id: Some(ChatId::from("c-2")),
            terminal_id: None,
        };

        let mut hist = NavHistory::new(t1.clone());
        hist.push(t2.clone());
        assert!(hist.can_go_back());
        assert_eq!(hist.go_back(), Some(t1.clone()));
        assert_eq!(hist.go_forward(), Some(t2));
        hist.remove_chat(&ChatId::from("c-2"));
        assert_eq!(hist.current(), Some(&t1));
        assert!(!hist.can_go_forward());
    }

    #[test]
    fn background_view_lru_evicts_oldest_when_capacity_exceeded() {
        let mut lru = BackgroundViewLru::new(2);
        assert_eq!(lru.touch(ChatId::from("a")), None);
        assert_eq!(lru.touch(ChatId::from("b")), None);
        assert_eq!(lru.touch(ChatId::from("a")), None);
        assert_eq!(lru.touch(ChatId::from("c")), Some(ChatId::from("b")));
        assert!(lru.contains(&ChatId::from("a")));
        assert!(lru.contains(&ChatId::from("c")));
        assert!(!lru.contains(&ChatId::from("b")));
    }

    #[test]
    fn relative_time_formats_expected_buckets_and_rollovers() {
        let base = 1_700_000_000_000;
        assert_eq!(format_relative_time(1_000, 30_000), "now");
        assert_eq!(format_relative_time(0, 5 * 60_000), "5m");
        assert_eq!(format_relative_time(0, 3 * 3_600_000), "3h");
        assert_eq!(format_relative_time(0, 2 * 86_400_000), "2d");

        assert_eq!(format_relative_time(base, base), "now");
        assert_eq!(next_relative_time_refresh_delay_ms(base, base), 60_250);
        let after_first_rollover = base + next_relative_time_refresh_delay_ms(base, base);
        assert_eq!(format_relative_time(base, after_first_rollover), "1m");

        let after_second_rollover =
            after_first_rollover + next_relative_time_refresh_delay_ms(base, after_first_rollover);
        assert_eq!(format_relative_time(base, after_second_rollover), "2m");
        let one_hour_in = base + 3_600_250;
        assert_eq!(format_relative_time(base, one_hour_in), "1h");
        assert_eq!(
            next_relative_time_refresh_delay_ms(base, one_hour_in),
            3_600_000
        );
    }

    #[test]
    fn frame_rate_limit_coalesce_covers_display_rates_and_hidden_state() {
        use std::time::Duration;

        use nmd_protocol::state::FrameRateLimit;

        use super::{
            HIDDEN_PUBLISHER_COALESCE_MS, effective_coalesce_ms, publisher_coalesce_ms_for_display,
        };

        let hz_144 = Some(Duration::from_secs(1) / 144);
        let hz_120 = Some(Duration::from_secs(1) / 120);
        let hz_60 = Some(Duration::from_secs(1) / 60);
        let hz_240 = Some(Duration::from_secs(1) / 240);

        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Vsync, hz_144),
            6
        );
        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Vsync, hz_120),
            8
        );
        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Vsync, hz_60),
            16
        );
        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Vsync, hz_240),
            4
        );
        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Vsync, None),
            16
        );
        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Fps144, hz_60),
            6
        );
        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Fps120, hz_60),
            8
        );
        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Fps60, hz_144),
            16
        );
        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Fps30, hz_144),
            33
        );

        for variant in FrameRateLimit::ALL {
            assert_eq!(
                effective_coalesce_ms(*variant, false, hz_144),
                HIDDEN_PUBLISHER_COALESCE_MS
            );
            assert_eq!(
                effective_coalesce_ms(*variant, true, hz_144),
                publisher_coalesce_ms_for_display(*variant, hz_144)
            );
        }
    }

    #[test]
    fn fallback_active_target_respects_tab_order_and_syncs_workspace_on_cross_workspace_fallback() {
        use std::collections::BTreeMap;

        use nmd_base::id::{ProviderId, TerminalId};
        use nmd_protocol::chat::ChatPhase;
        use nmd_protocol::provider::ProviderType;
        use nmd_protocol::workspace::WorkspaceType;
        use nmd_storage::records::{TerminalPlacement, WorkspaceConfig};

        use super::{
            ChatActivitySummary, ChatSummary, FallbackActiveTarget, TerminalRuntimeState,
            TerminalSummary, chat_tab_order_key, resolve_fallback_active_target,
            terminal_tab_order_key,
        };

        let ws1 = WorkspaceConfig {
            id: WorkspaceId::from("ws-1"),
            name: "One".to_string(),
            root_path: "/tmp/one".to_string(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: None,
            workspace_type: WorkspaceType::Standard,
            bot_id: None,
            pinned: false,
            temporary: false,
            created_at_ms: 1,
            updated_at_ms: 1,
        };

        let ws2 = WorkspaceConfig {
            id: WorkspaceId::from("ws-2"),
            name: "Two".to_string(),
            root_path: "/tmp/two".to_string(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: None,
            workspace_type: WorkspaceType::Standard,
            bot_id: None,
            pinned: false,
            temporary: false,
            created_at_ms: 2,
            updated_at_ms: 2,
        };
        let workspaces = vec![ws1.clone(), ws2.clone()];

        let make_chat = |id: &str, ws: &str| ChatSummary {
            chat_id: ChatId::from(id),
            workspace_id: WorkspaceId::from(ws),
            provider_id: ProviderId::from("claude"),
            provider_type: ProviderType::Claude,
            cwd: "/tmp".to_string(),
            auto_title: id.to_string(),
            title: id.to_string(),
            has_custom_title: false,
            phase: ChatPhase::Ready,
            hibernated: false,
            pinned: false,
            has_external_update: false,
            activity: ChatActivitySummary::default(),
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            created_at_ms: 1,
            updated_at_ms: 1,
            last_activity_at_ms: None,
            bot_id: None,
            persisted: true,
        };

        let make_term = |id: &str, ws: &str| TerminalSummary {
            id: TerminalId::from(id),
            workspace_id: WorkspaceId::from(ws),
            placement: TerminalPlacement::WorkspaceTab,
            profile_id: None,
            cwd: "/tmp".to_string(),
            shell: "/bin/zsh".to_string(),
            title: id.to_string(),
            custom_title: None,
            hibernated: false,
            state: TerminalRuntimeState::Running,
            busy: false,
            uses_conpty: false,
            cols: 80,
            rows: 24,
            created_at_ms: 1,
            updated_at_ms: 1,
        };

        // 1. Respects workspace tab order when a terminal precedes a chat in the preferred workspace.
        let chats = vec![make_chat("c-1", "ws-1"), make_chat("c-2", "ws-2")];
        let terminals = vec![make_term("t-1", "ws-1")];
        let mut tab_order = BTreeMap::new();

        tab_order.insert(
            ws1.id.clone(),
            vec![
                terminal_tab_order_key(&TerminalId::from("t-1")),
                chat_tab_order_key(&ChatId::from("c-1")),
            ],
        );

        assert_eq!(
            resolve_fallback_active_target(
                Some(&ws1.id),
                &workspaces,
                &[],
                &tab_order,
                &chats,
                &terminals,
            ),
            Some(FallbackActiveTarget::Terminal(
                ws1.id.clone(),
                TerminalId::from("t-1")
            ))
        );

        // 2. Deleting the last tab in ws-1 updates both workspace_id and target to ws-2.
        let ws2_only_chats = vec![make_chat("c-2", "ws-2")];

        let target = resolve_fallback_active_target(
            Some(&ws1.id),
            &workspaces,
            &[],
            &BTreeMap::new(),
            &ws2_only_chats,
            &[],
        );

        assert_eq!(
            target,
            Some(FallbackActiveTarget::Chat(
                ws2.id.clone(),
                ChatId::from("c-2")
            ))
        );

        // 3. When no tabs exist anywhere, stays on preferred_workspace if it still exists.
        assert_eq!(
            resolve_fallback_active_target(
                Some(&ws2.id),
                &workspaces,
                &[],
                &BTreeMap::new(),
                &[],
                &[],
            ),
            Some(FallbackActiveTarget::Workspace(ws2.id.clone()))
        );

        // 4. After workspace removal with no preferred workspace, picks first remaining workspace.
        assert_eq!(
            resolve_fallback_active_target(None, &workspaces, &[], &BTreeMap::new(), &[], &[]),
            Some(FallbackActiveTarget::Workspace(ws1.id))
        );

        // 5. No workspaces and no tabs returns None.
        assert_eq!(
            resolve_fallback_active_target(None, &[], &[], &BTreeMap::new(), &[], &[]),
            None
        );
    }

    #[test]
    fn desktop_attention_policy_maps_triggers_foreground_and_preferences() {
        use nmd_protocol::chat::TurnOutcome;

        use super::{
            DesktopAttentionDecision, DesktopAttentionInput, DesktopAttentionTrigger,
            DesktopNotificationKind, evaluate_desktop_attention,
        };

        let eval = |trigger, fg, on_turn, on_approval| {
            evaluate_desktop_attention(DesktopAttentionInput {
                trigger,
                is_foreground_chat: fg,
                notify_on_turn_complete: on_turn,
                notify_on_approval: on_approval,
            })
        };

        // Foreground active chat stays silent and read across all triggers.
        for trigger in [
            DesktopAttentionTrigger::TurnFinished,
            DesktopAttentionTrigger::TurnFailed,
            DesktopAttentionTrigger::ApprovalNeeded,
            DesktopAttentionTrigger::QuestionAsked,
            DesktopAttentionTrigger::ArtifactReviewNeeded,
            DesktopAttentionTrigger::TurnSettled(TurnOutcome::Completed),
            DesktopAttentionTrigger::TurnSettled(TurnOutcome::Error),
            DesktopAttentionTrigger::TurnSettled(TurnOutcome::Cancelled),
        ] {
            assert_eq!(
                eval(trigger, true, true, true),
                DesktopAttentionDecision::default()
            );
        }

        // Interaction and review prompts notify when enabled without setting unread.
        for trigger in [
            DesktopAttentionTrigger::ApprovalNeeded,
            DesktopAttentionTrigger::QuestionAsked,
            DesktopAttentionTrigger::ArtifactReviewNeeded,
        ] {
            assert_eq!(
                eval(trigger, false, false, true),
                DesktopAttentionDecision {
                    mark_unread: false,
                    desktop_notification: Some(DesktopNotificationKind::ApprovalNeeded),
                }
            );
            assert_eq!(
                eval(trigger, false, true, false),
                DesktopAttentionDecision {
                    mark_unread: false,
                    desktop_notification: None,
                }
            );
        }

        // Completed and failed turns mark unread and notify when turn notifications are enabled.
        for trigger in [
            DesktopAttentionTrigger::TurnFinished,
            DesktopAttentionTrigger::TurnFailed,
            DesktopAttentionTrigger::TurnSettled(TurnOutcome::Completed),
            DesktopAttentionTrigger::TurnSettled(TurnOutcome::Error),
        ] {
            assert_eq!(
                eval(trigger, false, true, false),
                DesktopAttentionDecision {
                    mark_unread: true,
                    desktop_notification: Some(DesktopNotificationKind::TurnComplete),
                }
            );
            assert_eq!(
                eval(trigger, false, false, true),
                DesktopAttentionDecision {
                    mark_unread: true,
                    desktop_notification: None,
                }
            );
        }

        // Cancelled turns never mark unread or emit notifications.
        assert_eq!(
            eval(
                DesktopAttentionTrigger::TurnSettled(TurnOutcome::Cancelled),
                false,
                true,
                true
            ),
            DesktopAttentionDecision::default()
        );
    }

    #[test]
    fn feed_bucket_and_badge_counts_avoid_double_counting_needs_you_and_working() {
        use nmd_base::id::ProviderId;
        use nmd_protocol::chat::{ChatFeedBucket, ChatPhase};
        use nmd_protocol::provider::ProviderType;

        use super::{ChatActivitySummary, ChatSummary, FeedBadgeCounts};

        let make = |id: &str| ChatSummary {
            chat_id: ChatId::from(id),
            workspace_id: WorkspaceId::from("ws-1"),
            provider_id: ProviderId::from("claude"),
            provider_type: ProviderType::Claude,
            cwd: "/tmp".to_string(),
            auto_title: id.to_string(),
            title: id.to_string(),
            has_custom_title: false,
            phase: ChatPhase::Ready,
            hibernated: false,
            pinned: false,
            has_external_update: false,
            activity: ChatActivitySummary::default(),
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            created_at_ms: 1,
            updated_at_ms: 1,
            last_activity_at_ms: Some(1),
            bot_id: None,
            persisted: true,
        };

        let mut blocker_and_unread = make("c-blocker");
        blocker_and_unread.activity.pending_blocker_title = Some("Approve tool".into());
        blocker_and_unread.activity.has_unread = true;

        let mut plan_review = make("c-plan");
        plan_review.activity.plan_artifact_awaiting_review = true;
        plan_review.activity.has_unread = true;

        let mut working_with_unread = make("c-working");
        working_with_unread.phase = ChatPhase::Prompting;
        working_with_unread.activity.has_unread = true;

        let mut subagent_working = make("c-subagent");
        subagent_working.activity.active_subagent_count = 1;
        subagent_working.activity.has_unread = true;

        let mut bg_task_working = make("c-bg");
        bg_task_working.activity.active_background_task_count = 1;

        let mut unread_only = make("c-unread");
        unread_only.activity.has_unread = true;

        let earlier = make("c-earlier");

        assert_eq!(blocker_and_unread.feed_bucket(), ChatFeedBucket::NeedsYou);
        assert_eq!(plan_review.feed_bucket(), ChatFeedBucket::NeedsYou);
        assert_eq!(working_with_unread.feed_bucket(), ChatFeedBucket::Working);
        assert_eq!(subagent_working.feed_bucket(), ChatFeedBucket::Working);
        assert_eq!(bg_task_working.feed_bucket(), ChatFeedBucket::Working);
        assert_eq!(unread_only.feed_bucket(), ChatFeedBucket::Unread);
        assert_eq!(earlier.feed_bucket(), ChatFeedBucket::Earlier);

        let chats = [
            blocker_and_unread,
            plan_review,
            working_with_unread,
            subagent_working,
            bg_task_working,
            unread_only,
            earlier,
        ];

        assert_eq!(
            FeedBadgeCounts::from_chats(&chats),
            FeedBadgeCounts {
                needs_you: 2,
                unread: 1,
            }
        );
    }

    fn sample_chat(id: &str, ws: &str, hibernated: bool) -> super::ChatSummary {
        use nmd_base::id::ProviderId;
        use nmd_protocol::chat::ChatPhase;
        use nmd_protocol::provider::ProviderType;

        super::ChatSummary {
            chat_id: ChatId::from(id),
            workspace_id: WorkspaceId::from(ws),
            provider_id: ProviderId::from("claude"),
            provider_type: ProviderType::Claude,
            cwd: "/tmp".to_string(),
            auto_title: id.to_string(),
            title: id.to_string(),
            has_custom_title: false,
            phase: ChatPhase::Ready,
            hibernated,
            pinned: false,
            has_external_update: false,
            activity: super::ChatActivitySummary::default(),
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            created_at_ms: 1,
            updated_at_ms: 1,
            last_activity_at_ms: Some(1),
            bot_id: None,
            persisted: true,
        }
    }

    fn sample_terminal(
        id: &str,
        ws: &str,
        placement: super::TerminalPlacement,
    ) -> super::TerminalSummary {
        use nmd_base::id::TerminalId;

        super::TerminalSummary {
            id: TerminalId::from(id),
            workspace_id: WorkspaceId::from(ws),
            placement,
            profile_id: None,
            custom_title: None,
            title: id.to_string(),
            shell: "/bin/zsh".to_string(),
            cwd: "/tmp".to_string(),
            state: super::TerminalRuntimeState::Running,
            hibernated: false,
            busy: false,
            uses_conpty: false,
            cols: 80,
            rows: 24,
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    #[test]
    fn terminal_summary_tracks_hibernated_and_spawn_failed_states() {
        use super::{TerminalPlacement, TerminalRuntimeState};

        let mut term = sample_terminal("t1", "ws-1", TerminalPlacement::WorkspaceTab);
        assert!(!term.is_hibernated());
        assert_eq!(term.spawn_error(), None);

        term.state = TerminalRuntimeState::SpawnFailed("missing shell".to_string());
        assert_eq!(term.spawn_error(), Some("missing shell"));
        assert!(!term.is_busy_or_spawning());

        term.state = TerminalRuntimeState::Hibernated;
        assert!(term.is_hibernated());
        assert!(!term.is_busy_or_spawning());
    }

    #[test]
    fn count_hibernatable_workspace_tabs_counts_awake_chats_and_workspace_terminals_only() {
        use super::{TerminalPlacement, TerminalRuntimeState, count_hibernatable_workspace_tabs};

        let ws = WorkspaceId::from("ws-1");
        let awake_chat = sample_chat("c1", "ws-1", false);
        let hibernated_chat = sample_chat("c2", "ws-1", true);
        let other_ws_chat = sample_chat("c3", "ws-2", false);
        let awake_tab = sample_terminal("t1", "ws-1", TerminalPlacement::WorkspaceTab);

        let mut hibernated_tab = sample_terminal("t2", "ws-1", TerminalPlacement::WorkspaceTab);
        hibernated_tab.hibernated = true;
        hibernated_tab.state = TerminalRuntimeState::Hibernated;

        let drawer = sample_terminal(
            "d1",
            "ws-1",
            TerminalPlacement::ChatDrawer {
                chat_id: ChatId::from("c1"),
                open: true,
            },
        );

        let chats = [awake_chat, hibernated_chat, other_ws_chat];
        let terms = [awake_tab, hibernated_tab, drawer];

        assert_eq!(count_hibernatable_workspace_tabs(&ws, &chats, &terms), 2);
    }
}
