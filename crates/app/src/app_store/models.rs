//! Shell summary data models, navigation history, background view LRU, and workspace tab ordering helpers.

use std::collections::{BTreeMap, HashSet, VecDeque};

use gpui::{App, SharedString};
use nmd_i18n::tr;
use nmd_protocol::chat::ChatPhase;
use nmd_protocol::id::{
    ChatId, ProviderId, TerminalId, TerminalProfileId, TranscriptItemId, WorkspaceId,
};
use nmd_protocol::provider::ProviderKind;
use nmd_protocol::terminal::{
    DEFAULT_TERMINAL_DRAWER_HEIGHT, MAX_TERMINAL_DRAWER_HEIGHT, MIN_TERMINAL_DRAWER_HEIGHT,
    TerminalPlacement, TerminalProfile, TerminalRecord,
};
use nmd_protocol::workspace::WorkspaceConfig;
use nmd_storage::records::ChatRecord;
use nmd_terminal::{find_terminal_profile, resolve_terminal_display_title};

pub const SIDEBAR_DEFAULT_WIDTH: f32 = 240.0;
pub const SIDEBAR_MIN_WIDTH: f32 = 200.0;
pub const SIDEBAR_MAX_WIDTH: f32 = 400.0;
pub const MAX_CACHED_BACKGROUND_VIEWS: usize = 5;
pub const MAX_NAV_HISTORY: usize = 64;
const CHAT_TAB_ORDER_PREFIX: &str = "chat:";
const TERMINAL_TAB_ORDER_PREFIX: &str = "terminal:";

/// 5-state runtime lifecycle of a terminal tab or chat drawer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TerminalRuntimeState {
    #[default]
    Dormant,
    Hibernated,
    Spawning,
    Running,
    Exited(Option<i32>),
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

    pub fn is_busy_or_spawning(&self) -> bool {
        !self.hibernated && (self.busy || self.state == TerminalRuntimeState::Spawning)
    }

    pub fn display_title(&self, profiles: &[TerminalProfile], fallback: &str) -> String {
        let profile_name = find_terminal_profile(profiles, self.profile_id.as_deref())
            .map(|profile| profile.name.as_str());

        resolve_terminal_display_title(
            self.custom_title.as_deref(),
            &self.title,
            profile_name,
            &self.shell,
            fallback,
        )
    }

    pub fn to_record(&self) -> TerminalRecord {
        TerminalRecord {
            id: self.id.clone(),
            workspace_id: self.workspace_id.clone(),
            placement: self.placement.clone(),
            profile_id: self.profile_id.clone(),
            cwd: self.cwd.clone(),
            shell: self.shell.clone(),
            title: self.title.clone(),
            custom_title: self.custom_title.clone(),
            hibernated: self.hibernated,
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
        }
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
    Gallery,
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
    pub pending_deny_option_id: Option<String>,
    pub changed_files: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatSummary {
    pub chat_id: ChatId,
    pub workspace_id: WorkspaceId,
    pub provider_id: ProviderId,
    pub provider_kind: ProviderKind,
    pub cwd: String,
    pub title: String,
    pub phase: ChatPhase,
    pub hibernated: bool,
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
}

impl From<ChatRecord> for ChatSummary {
    fn from(record: ChatRecord) -> Self {
        let title = record.effective_title().to_string();

        Self {
            chat_id: record.chat_id,
            workspace_id: record.workspace_id,
            provider_id: record
                .provider_id
                .unwrap_or_else(|| ProviderId::from(record.provider_kind.as_str())),
            provider_kind: record.provider_kind,
            cwd: record.cwd,
            title,
            phase: ChatPhase::Idle,
            hibernated: record.hibernated,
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

/// Narrow projection observed by `MainView` to isolate root shell layout from sidebar/chat churn.
pub fn resolve_workspace_tabs(
    workspace_id: &WorkspaceId,
    tab_order: &BTreeMap<WorkspaceId, Vec<String>>,
    chats: &[ChatSummary],
    terminals: &[TerminalSummary],
) -> Vec<WorkspaceTabRef> {
    let mut ordered = Vec::new();
    let mut seen_chats: HashSet<&ChatId> = HashSet::new();
    let mut seen_terms: HashSet<&TerminalId> = HashSet::new();

    if let Some(entries) = tab_order.get(workspace_id) {
        for raw in entries {
            match WorkspaceTabRef::parse_order_key(raw) {
                WorkspaceTabRef::Chat(id) => {
                    if let Some(chat) = chats
                        .iter()
                        .find(|c| &c.workspace_id == workspace_id && c.chat_id == id)
                        && seen_chats.insert(&chat.chat_id)
                    {
                        ordered.push(WorkspaceTabRef::Chat(id));
                    }
                }
                WorkspaceTabRef::Terminal(id) => {
                    if let Some(term) = terminals.iter().find(|t| {
                        &t.workspace_id == workspace_id && t.is_workspace_tab() && t.id == id
                    }) && seen_terms.insert(&term.id)
                    {
                        ordered.push(WorkspaceTabRef::Terminal(id));
                    }
                }
            }
        }
    }

    for chat in chats {
        if &chat.workspace_id == workspace_id && seen_chats.insert(&chat.chat_id) {
            ordered.push(WorkspaceTabRef::Chat(chat.chat_id.clone()));
        }
    }

    for term in terminals {
        if &term.workspace_id == workspace_id
            && term.is_workspace_tab()
            && seen_terms.insert(&term.id)
        {
            ordered.push(WorkspaceTabRef::Terminal(term.id.clone()));
        }
    }

    ordered
}

pub fn is_chat_busy(chat: &ChatSummary) -> bool {
    !chat.hibernated
        && matches!(
            chat.phase,
            ChatPhase::Starting
                | ChatPhase::Replaying
                | ChatPhase::Prompting
                | ChatPhase::Cancelling
                | ChatPhase::AwaitingPermission
        )
}

pub(super) fn chat_tab_order_key(chat_id: &ChatId) -> String {
    format!("{CHAT_TAB_ORDER_PREFIX}{}", chat_id.as_str())
}

pub(super) fn terminal_tab_order_key(terminal_id: &TerminalId) -> String {
    format!("{TERMINAL_TAB_ORDER_PREFIX}{}", terminal_id.as_str())
}

pub(super) fn parse_chat_tab_order_key(raw: &str) -> Option<&str> {
    if raw.starts_with(TERMINAL_TAB_ORDER_PREFIX) {
        return None;
    }

    Some(raw.strip_prefix(CHAT_TAB_ORDER_PREFIX).unwrap_or(raw))
}

pub(super) fn clamp_terminal_drawer_height(height: u32) -> u32 {
    if height == 0 {
        return DEFAULT_TERMINAL_DRAWER_HEIGHT;
    }

    height.clamp(MIN_TERMINAL_DRAWER_HEIGHT, MAX_TERMINAL_DRAWER_HEIGHT)
}

pub(super) fn apply_workspace_tab_order(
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

        let mut ws_chats: Vec<ChatSummary> =
            slot_indices.iter().map(|&idx| chats[idx].clone()).collect();

        if let Some(saved_order) = workspace_tab_order.get(&ws.id).cloned() {
            let mut reordered = Vec::with_capacity(ws_chats.len());
            let mut used = vec![false; ws_chats.len()];

            for entry in &saved_order {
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

            workspace_tab_order.insert(ws.id.clone(), normalized);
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

/// Resolves a persisted conversation title for UI display, falling back to the localized
/// default title when legacy or untitled SQLite rows store an empty string.
pub fn display_chat_title(raw_title: &str, cx: &App) -> SharedString {
    let trimmed = raw_title.trim();

    if trimmed.is_empty() {
        tr!(cx, "chat.default_title")
    } else {
        SharedString::from(trimmed.to_string())
    }
}

/// Formats a compact muted timestamp for sidebar rows (`now`, `5m`, `2h`, `3d`).
pub fn format_relative_time(updated_at_ms: u64, current_ms: u64) -> String {
    let elapsed_secs = current_ms.saturating_sub(updated_at_ms) / 1000;

    if elapsed_secs < 60 {
        "now".to_string()
    } else if elapsed_secs < 3600 {
        format!("{}m", elapsed_secs / 60)
    } else if elapsed_secs < 86_400 {
        format!("{}h", elapsed_secs / 3600)
    } else {
        format!("{}d", elapsed_secs / 86_400)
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

pub(super) fn normalize_workspace_path_key(raw: &str) -> String {
    let trimmed = raw.trim();

    if cfg!(windows) {
        let stripped = if let Some(unc) = trimmed
            .strip_prefix(r"\\?\UNC\")
            .or_else(|| trimmed.strip_prefix(r"\\?\unc\"))
        {
            format!(r"\\{unc}")
        } else if let Some(local) = trimmed.strip_prefix(r"\\?\") {
            local.to_string()
        } else {
            trimmed.to_string()
        };

        let unified = stripped.replace('/', r"\");
        let without_trailing = unified.trim_end_matches('\\');

        let canonical = if without_trailing.len() == 2 && without_trailing.ends_with(':') {
            format!(r"{without_trailing}\")
        } else if without_trailing.is_empty() {
            unified
        } else {
            without_trailing.to_string()
        };

        canonical.to_ascii_lowercase()
    } else if trimmed == "/" {
        "/".to_string()
    } else {
        trimmed.trim_end_matches('/').to_string()
    }
}
