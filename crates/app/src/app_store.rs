//! Narrow desktop shell state store coordinating workspaces, chat summaries, navigation history,
//! background view LRU eviction, and persisted preferences.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::env;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use gpui::{App, Context, SharedString, TextRenderingMode, WindowAppearance};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::ChatPhase;
use nmd_protocol::id::{
    ChatId, McpServerId, ProviderId, TerminalId, TerminalProfileId, ThemeId, TranscriptItemId,
    WorkspaceId,
};
use nmd_protocol::mcp::{McpServerConfig, McpServerScope, McpTransportConfig};
use nmd_protocol::provider::{
    DiscoveredProviderModel, ProviderConfig, ProviderEnvVar, ProviderKind, ProviderStatusSnapshot,
};
use nmd_protocol::state::{
    AppPreferences, AppPreferencesPatch, BusySubmitBehavior, ChatWidthPreference,
    DEFAULT_STATUS_BAR_ITEMS, DesktopUiStatePatch, FontAntialiasing, FrameRateLimit,
    LocalePreference, PersistedWindowBounds, ResolvedLocale, SendShortcut, StatusBarItemConfig,
    StatusBarItemId, ThemeContrastPreference, ThemePreference, UpdateChannel, clamp_chat_font_size,
    clamp_transcript_font_size, normalize_font_family_preference, normalize_status_bar_items,
};
use nmd_protocol::terminal::{
    DEFAULT_TERMINAL_DRAWER_HEIGHT, MAX_TERMINAL_DRAWER_HEIGHT, MIN_TERMINAL_DRAWER_HEIGHT,
    TerminalPlacement, TerminalPreferencesPatch, TerminalProfile, TerminalProfileIcon,
    TerminalRecord, normalize_terminal_custom_title,
};
use nmd_protocol::theme::{
    CustomThemeFile, DEFAULT_THEME_ID, DiffPalettePreference, ThemeAppearance, builtin_themes,
};
use nmd_protocol::workspace::{
    ChatLifecycle, ExternalChatSyncState, ExternalChatSyncStatus, WorkspaceConfig,
};
use nmd_runtime::workspace::{
    McpImportConflictStrategy, McpImportReport, ParsedMcpImport, normalize_mcp_key_value_entries,
    sort_mcp_servers, validate_mcp_http_url,
};
use nmd_storage::records::{ChatRecord, RepoScriptTrustRecord};
use nmd_terminal::{
    merge_profiles, resolve_default_shell, resolve_effective_default_profile, resolve_profile_cwd,
};
use nmd_ui::{
    DiffPalette, MotionConfig, Theme, ThemeColorSpec, ThemeContrast, ThemeDiffSpec, ThemeMode,
    ThemeSpec, TypographyScale, UiLabels, is_dark_window, parse_css_color,
    resolve_default_mono_font_family, resolve_default_ui_font_family,
};
use uuid::Uuid;

use crate::menus::refresh_app_menus;
use crate::notifications::{
    DesktopNotification, DesktopNotificationKind, DesktopNotificationSink, PhaseNotificationInput,
    evaluate_phase_notification,
};
#[cfg(not(test))]
use crate::notifications::{dismiss_os_notification, submit_os_notification};
use crate::runtime_bridge::{HydratedShellState, RuntimeBridge, now_ms};
use crate::shortcuts::{apply_keybindings, normalize_shortcut_spec};
use crate::terminal_format::{find_terminal_profile, resolve_terminal_display_title};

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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShellLayoutSlice {
    pub sidebar_open: bool,
    pub sidebar_width_px: u32,
    pub active_surface: ActiveSurface,
}

/// Narrow projection observed by `TopbarView` so background chat/terminal updates cause zero topbar redraws.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopbarSlice {
    pub sidebar_open: bool,
    pub sidebar_width_px: u32,
    pub workspace_id: Option<WorkspaceId>,
    pub workspace_name: Option<String>,
    pub chat_id: Option<ChatId>,
    pub chat_title: Option<String>,
    pub active_chat_hibernated: bool,
    pub active_chat_drawer_open: bool,
    pub active_terminal: Option<TerminalSummary>,
    pub active_terminal_display_title: Option<String>,
    pub active_terminal_profile_icon: Option<TerminalProfileIcon>,
    pub active_surface: ActiveSurface,
    pub can_go_back: bool,
    pub can_go_forward: bool,
}

/// Lightweight provider visual metadata projected to `SidebarView` for row icons and `NewTabMenu`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarProviderSummary {
    pub id: ProviderId,
    pub name: String,
    pub kind: ProviderKind,
    pub icon: String,
    pub accent_color: Option<String>,
    pub enabled: bool,
}

/// Narrow projection observed by `SidebarView`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarSlice {
    pub workspaces: Vec<WorkspaceConfig>,
    pub collapsed_workspaces: Vec<WorkspaceId>,
    pub chats: Vec<ChatSummary>,
    pub terminals: Vec<TerminalSummary>,
    pub workspace_tab_order: BTreeMap<WorkspaceId, Vec<String>>,
    pub providers: Vec<SidebarProviderSummary>,
    pub default_provider_id: ProviderId,
    pub terminal_profiles: Vec<TerminalProfile>,
    pub default_terminal_profile_id: Option<TerminalProfileId>,
    pub active_workspace_id: Option<WorkspaceId>,
    pub active_chat_id: Option<ChatId>,
    pub active_terminal_id: Option<TerminalId>,
    pub active_surface: ActiveSurface,
}

/// Narrow projection observed by `WorkspaceView` so background chat/terminal status updates cause zero redraws.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveContentSlice {
    pub active_surface: ActiveSurface,
    pub active_workspace: Option<WorkspaceConfig>,
    pub active_chat: Option<ChatSummary>,
    pub active_terminal: Option<TerminalSummary>,
    pub active_chat_drawer: Option<TerminalSummary>,
    pub terminal_drawer_height: u32,
    pub terminal_prefs_revision: u64,
    pub active_chat_external_sync: Option<ExternalChatSyncStatus>,
    pub monitor_external_session_changes: bool,
    pub parent_chat_title: Option<String>,
    pub parent_chat_available: bool,
    pub provider_name: Option<String>,
    pub providers_revision: u64,
    pub chat_width: ChatWidthPreference,
    pub frame_rate_limit: FrameRateLimit,
    pub runtime_ready: bool,
    pub runtime_error: Option<String>,
    pub cached_background_views: usize,
}

/// Narrow projection observed by `ComposerView` for user input preferences and provider list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerPrefsSlice {
    pub send_shortcut: SendShortcut,
    pub busy_submit_behavior: BusySubmitBehavior,
    pub codex_merge_skills_in_slash: bool,
    pub chat_width: ChatWidthPreference,
    pub providers: Vec<ProviderConfig>,
}

/// Narrow projection observed by `StatusBar` for metric visibility toggles and column width.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusBarPrefsSlice {
    pub items: Vec<StatusBarItemConfig>,
    pub chat_width: ChatWidthPreference,
}

/// Top-level GPUI metadata store backing the desktop shell.
pub struct AppStore {
    bridge: RuntimeBridge,
    workspaces: Vec<WorkspaceConfig>,
    providers: Vec<ProviderConfig>,
    global_env: Vec<ProviderEnvVar>,
    provider_model_caches: BTreeMap<ProviderId, Vec<DiscoveredProviderModel>>,
    refreshing_model_providers: HashSet<ProviderId>,
    provider_statuses: BTreeMap<ProviderId, ProviderStatusSnapshot>,
    providers_last_checked_ms: Option<u64>,
    providers_revision: u64,
    chats: Vec<ChatSummary>,
    terminals: Vec<TerminalSummary>,
    detected_terminal_profiles: Vec<TerminalProfile>,
    terminal_prefs_revision: u64,
    external_sync_statuses: HashMap<ChatId, ExternalChatSyncStatus>,
    collapsed_workspaces: HashSet<WorkspaceId>,
    workspace_tab_order: BTreeMap<WorkspaceId, Vec<String>>,
    active_workspace_id: Option<WorkspaceId>,
    active_chat_id: Option<ChatId>,
    active_terminal_id: Option<TerminalId>,
    terminal_drawer_height: u32,
    active_surface: ActiveSurface,
    sidebar_open: bool,
    sidebar_width: f32,
    nav_history: NavHistory,
    background_views: BackgroundViewLru,
    last_evicted_chat_id: Option<ChatId>,
    preferences: AppPreferences,
    custom_themes: Vec<CustomThemeFile>,
    mcp_servers: Vec<McpServerConfig>,
    repo_script_trusts: Vec<RepoScriptTrustRecord>,
    system_appearance: WindowAppearance,
    system_locale: ResolvedLocale,
    window_bounds: Option<PersistedWindowBounds>,
    onboarding_completed: bool,
    contrast: ThemeContrast,
    default_ui_font_family: SharedString,
    default_mono_font_family: SharedString,
    runtime_ready: bool,
    runtime_error: Option<String>,
    window_visible: bool,
    window_active: bool,
    display_refresh_interval: Option<Duration>,
    notification_sink: Option<DesktopNotificationSink>,
}

impl AppStore {
    pub fn hydrate(
        bridge: RuntimeBridge,
        hydrated: HydratedShellState,
        system_appearance: WindowAppearance,
        cx: &mut Context<Self>,
    ) -> Self {
        let workspaces = hydrated.workspaces;
        let providers = hydrated.providers;
        let global_env = hydrated.global_env;
        let provider_model_caches = hydrated.provider_model_caches;

        let mut chats: Vec<ChatSummary> =
            hydrated.chats.into_iter().map(ChatSummary::from).collect();

        let terminals: Vec<TerminalSummary> = hydrated
            .terminals
            .into_iter()
            .map(TerminalSummary::from)
            .collect();

        let ui_state = hydrated.persisted_app_state.desktop_ui;
        let preferences = hydrated.persisted_app_state.preferences;
        let custom_themes = hydrated.custom_themes;
        let mcp_servers = hydrated.mcp_servers;
        let repo_script_trusts = hydrated.repo_script_trusts;

        let sidebar_open = !ui_state.sidebar_collapsed;

        let sidebar_width = clamp_sidebar_width(ui_state.sidebar_width as f32);
        let terminal_drawer_height = clamp_terminal_drawer_height(ui_state.terminal_drawer_height);
        let window_bounds = ui_state.window_bounds;

        let has_existing_user_data =
            !workspaces.is_empty() || !chats.is_empty() || !provider_model_caches.is_empty();

        let onboarding_completed = ui_state.onboarding_completed || has_existing_user_data;

        let should_persist_legacy_onboarding =
            !ui_state.onboarding_completed && has_existing_user_data;

        let collapsed_workspaces: HashSet<WorkspaceId> =
            ui_state.collapsed_workspace_ids.into_iter().collect();

        let mut workspace_tab_order = ui_state.workspace_tab_order;

        apply_workspace_tab_order(
            &mut chats,
            &terminals,
            &workspaces,
            &mut workspace_tab_order,
        );

        let active_terminal_id = ui_state.active_terminal_id.filter(|id| {
            terminals
                .iter()
                .any(|term| &term.id == id && term.is_workspace_tab())
        });

        let active_chat_id = if active_terminal_id.is_some() {
            None
        } else {
            ui_state
                .active_chat_id
                .filter(|id| chats.iter().any(|chat| &chat.chat_id == id))
                .or_else(|| chats.first().map(|chat| chat.chat_id.clone()))
        };

        let active_workspace_id = active_terminal_id
            .as_ref()
            .and_then(|term_id| {
                terminals
                    .iter()
                    .find(|term| &term.id == term_id)
                    .map(|term| term.workspace_id.clone())
            })
            .or_else(|| {
                active_chat_id.as_ref().and_then(|chat_id| {
                    chats
                        .iter()
                        .find(|chat| &chat.chat_id == chat_id)
                        .map(|chat| chat.workspace_id.clone())
                })
            })
            .or_else(|| {
                ui_state
                    .active_workspace_id
                    .filter(|id| workspaces.iter().any(|ws| &ws.id == id))
            })
            .or_else(|| workspaces.first().map(|ws| ws.id.clone()));

        let initial_target = NavTarget {
            surface: ActiveSurface::Workspace,
            workspace_id: active_workspace_id.clone(),
            chat_id: active_chat_id.clone(),
            terminal_id: active_terminal_id.clone(),
        };

        let mut background_views = BackgroundViewLru::default();

        if let Some(chat_id) = &active_chat_id
            && chats
                .iter()
                .any(|chat| &chat.chat_id == chat_id && !chat.hibernated)
        {
            background_views.touch(chat_id.clone());
        }

        let installed_fonts = cx.text_system().all_font_names();
        let default_ui_font_family = resolve_default_ui_font_family(&installed_fonts);
        let default_mono_font_family = resolve_default_mono_font_family(&installed_fonts);

        let initial_contrast = contrast_from_preference(preferences.theme_contrast);

        let store = Self {
            bridge,
            workspaces,
            providers,
            global_env,
            provider_model_caches,
            refreshing_model_providers: HashSet::new(),
            provider_statuses: BTreeMap::new(),
            providers_last_checked_ms: None,
            providers_revision: 0,
            chats,
            terminals,
            detected_terminal_profiles: Vec::new(),
            terminal_prefs_revision: 0,
            external_sync_statuses: HashMap::new(),
            collapsed_workspaces,
            workspace_tab_order,
            active_workspace_id,
            active_chat_id,
            active_terminal_id,
            terminal_drawer_height,
            active_surface: ActiveSurface::Workspace,
            sidebar_open,
            sidebar_width,
            nav_history: NavHistory::new(initial_target),
            background_views,
            last_evicted_chat_id: None,
            preferences,
            custom_themes,
            mcp_servers,
            repo_script_trusts,
            system_appearance,
            system_locale: initial_system_locale(),
            window_bounds,
            onboarding_completed,
            contrast: initial_contrast,
            default_ui_font_family,
            default_mono_font_family,
            runtime_ready: false,
            runtime_error: None,
            window_visible: true,
            window_active: true,
            display_refresh_interval: None,
            notification_sink: None,
        };

        store.apply_theme(cx);
        store.apply_locale(cx);
        store.sync_stream_coalesce();

        if should_persist_legacy_onboarding {
            store.persist_desktop_ui(DesktopUiStatePatch {
                onboarding_completed: Some(true),
                ..DesktopUiStatePatch::default()
            });
        }

        apply_keybindings(&store.preferences.keybindings, cx);

        cx.set_reduce_motion(store.preferences.reduce_motion);

        store
    }

    pub fn bridge(&self) -> &RuntimeBridge {
        &self.bridge
    }

    pub fn workspaces(&self) -> &[WorkspaceConfig] {
        &self.workspaces
    }

    pub fn providers(&self) -> &[ProviderConfig] {
        &self.providers
    }

    pub fn global_env(&self) -> &[ProviderEnvVar] {
        &self.global_env
    }

    pub fn provider_model_caches(&self) -> &BTreeMap<ProviderId, Vec<DiscoveredProviderModel>> {
        &self.provider_model_caches
    }

    pub fn provider_models(&self, provider_id: &ProviderId) -> &[DiscoveredProviderModel] {
        self.provider_model_caches
            .get(provider_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn is_provider_models_refreshing(&self, provider_id: &ProviderId) -> bool {
        self.refreshing_model_providers.contains(provider_id)
    }

    pub fn onboarding_completed(&self) -> bool {
        self.onboarding_completed
    }

    pub fn should_show_onboarding_on_startup(&self) -> bool {
        !self.onboarding_completed
    }

    pub fn set_onboarding_completed(&mut self, completed: bool, cx: &mut Context<Self>) {
        if self.onboarding_completed == completed {
            return;
        }

        self.onboarding_completed = completed;

        self.persist_desktop_ui(DesktopUiStatePatch {
            onboarding_completed: Some(completed),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn provider_statuses(&self) -> &BTreeMap<ProviderId, ProviderStatusSnapshot> {
        &self.provider_statuses
    }

    pub fn provider_status(&self, provider_id: &ProviderId) -> Option<&ProviderStatusSnapshot> {
        self.provider_statuses.get(provider_id)
    }

    pub fn providers_last_checked_ms(&self) -> Option<u64> {
        self.providers_last_checked_ms
    }

    pub fn default_provider_id(&self) -> &ProviderId {
        &self.preferences.default_provider_id
    }

    pub fn chats(&self) -> &[ChatSummary] {
        &self.chats
    }

    pub fn active_workspace_id(&self) -> Option<&WorkspaceId> {
        self.active_workspace_id.as_ref()
    }

    pub fn active_chat_id(&self) -> Option<&ChatId> {
        self.active_chat_id.as_ref()
    }

    pub fn active_surface(&self) -> ActiveSurface {
        self.active_surface
    }

    pub fn sidebar_open(&self) -> bool {
        self.sidebar_open
    }

    pub fn sidebar_width(&self) -> f32 {
        self.sidebar_width
    }

    pub fn preferences(&self) -> &AppPreferences {
        &self.preferences
    }

    pub fn custom_themes(&self) -> &[CustomThemeFile] {
        &self.custom_themes
    }

    pub fn mcp_servers(&self) -> &[McpServerConfig] {
        &self.mcp_servers
    }

    pub fn repo_script_trusts(&self) -> &[RepoScriptTrustRecord] {
        &self.repo_script_trusts
    }

    pub fn repo_script_trust_for(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Option<&RepoScriptTrustRecord> {
        self.repo_script_trusts
            .iter()
            .find(|record| &record.workspace_id == workspace_id)
    }

    pub fn is_window_visible(&self) -> bool {
        self.window_visible
    }

    pub fn display_refresh_interval(&self) -> Option<Duration> {
        self.display_refresh_interval
    }

    pub fn frame_rate_limit(&self) -> FrameRateLimit {
        self.preferences.frame_rate_limit
    }

    pub fn contrast(&self) -> ThemeContrast {
        self.contrast
    }

    pub fn runtime_ready(&self) -> bool {
        self.runtime_ready
    }

    pub fn runtime_error(&self) -> Option<&str> {
        self.runtime_error.as_deref()
    }

    pub fn last_evicted_chat_id(&self) -> Option<&ChatId> {
        self.last_evicted_chat_id.as_ref()
    }

    pub fn background_views(&self) -> &BackgroundViewLru {
        &self.background_views
    }

    pub fn active_workspace(&self) -> Option<&WorkspaceConfig> {
        let id = self.active_workspace_id.as_ref()?;

        self.workspaces.iter().find(|ws| &ws.id == id)
    }

    pub fn active_chat(&self) -> Option<&ChatSummary> {
        let id = self.active_chat_id.as_ref()?;

        self.chats.iter().find(|chat| &chat.chat_id == id)
    }

    pub fn default_provider_for_workspace(
        &self,
        workspace: &WorkspaceConfig,
    ) -> Option<&ProviderConfig> {
        let preferred_id = workspace
            .default_provider_id
            .as_ref()
            .unwrap_or(&self.preferences.default_provider_id);

        self.providers
            .iter()
            .find(|provider| provider.enabled && &provider.id == preferred_id)
            .or_else(|| self.providers.iter().find(|provider| provider.enabled))
            .or_else(|| self.providers.first())
    }

    pub fn default_provider(&self) -> Option<&ProviderConfig> {
        if let Some(workspace) = self.active_workspace() {
            return self.default_provider_for_workspace(workspace);
        }

        self.providers
            .iter()
            .find(|provider| {
                provider.enabled && provider.id == self.preferences.default_provider_id
            })
            .or_else(|| self.providers.iter().find(|provider| provider.enabled))
            .or_else(|| self.providers.first())
    }

    pub fn is_chat_id_busy(&self, chat_id: &ChatId) -> bool {
        self.chats
            .iter()
            .find(|chat| &chat.chat_id == chat_id)
            .is_some_and(is_chat_busy)
    }

    pub fn busy_chat_count_in_workspace(&self, workspace_id: &WorkspaceId) -> usize {
        self.chats
            .iter()
            .filter(|chat| &chat.workspace_id == workspace_id && is_chat_busy(chat))
            .count()
    }

    pub fn busy_terminal_count_in_workspace(&self, workspace_id: &WorkspaceId) -> usize {
        self.terminals
            .iter()
            .filter(|term| &term.workspace_id == workspace_id && term.is_busy_or_spawning())
            .count()
    }

    pub fn busy_tab_count_in_workspace(&self, workspace_id: &WorkspaceId) -> usize {
        self.busy_chat_count_in_workspace(workspace_id)
            + self.busy_terminal_count_in_workspace(workspace_id)
    }

    pub fn open_chat_count_in_workspace(&self, workspace_id: &WorkspaceId) -> usize {
        self.chats
            .iter()
            .filter(|chat| &chat.workspace_id == workspace_id)
            .count()
    }

    pub fn open_tab_count_in_workspace(&self, workspace_id: &WorkspaceId) -> usize {
        self.open_chat_count_in_workspace(workspace_id)
            + self
                .terminals
                .iter()
                .filter(|term| &term.workspace_id == workspace_id && term.is_workspace_tab())
                .count()
    }

    pub fn non_hibernated_chat_count_in_workspace(&self, workspace_id: &WorkspaceId) -> usize {
        self.chats
            .iter()
            .filter(|chat| &chat.workspace_id == workspace_id && !chat.hibernated)
            .count()
    }

    pub fn non_hibernated_tab_count_in_workspace(&self, workspace_id: &WorkspaceId) -> usize {
        self.non_hibernated_chat_count_in_workspace(workspace_id)
            + self
                .terminals
                .iter()
                .filter(|term| {
                    &term.workspace_id == workspace_id
                        && term.is_workspace_tab()
                        && !term.hibernated
                })
                .count()
    }

    pub fn terminals(&self) -> &[TerminalSummary] {
        &self.terminals
    }

    pub fn terminal_by_id(&self, id: &TerminalId) -> Option<&TerminalSummary> {
        self.terminals.iter().find(|term| &term.id == id)
    }

    pub fn active_terminal_id(&self) -> Option<&TerminalId> {
        self.active_terminal_id.as_ref()
    }

    pub fn active_terminal(&self) -> Option<&TerminalSummary> {
        let id = self.active_terminal_id.as_ref()?;

        self.terminals
            .iter()
            .find(|term| &term.id == id && term.is_workspace_tab())
    }

    pub fn chat_drawer(&self, chat_id: &ChatId) -> Option<&TerminalSummary> {
        self.terminals
            .iter()
            .find(|term| term.drawer_chat_id() == Some(chat_id))
    }

    pub fn terminal_drawer_height(&self) -> u32 {
        self.terminal_drawer_height
    }

    pub fn detected_terminal_profiles(&self) -> &[TerminalProfile] {
        &self.detected_terminal_profiles
    }

    pub fn merged_terminal_profiles(&self) -> Vec<TerminalProfile> {
        merge_profiles(
            &self.detected_terminal_profiles,
            &self.preferences.terminal.profiles,
        )
    }

    pub fn effective_default_terminal_profile(&self) -> Option<TerminalProfile> {
        let merged = self.merged_terminal_profiles();

        resolve_effective_default_profile(
            &merged,
            self.preferences.terminal.default_profile_id.as_ref(),
        )
        .cloned()
    }

    /// Returns mixed Chat + standalone Terminal tabs for `workspace_id` in sidebar display order.
    pub fn workspace_tabs(&self, workspace_id: &WorkspaceId) -> Vec<WorkspaceTabRef> {
        let mut ordered = Vec::new();
        let mut seen_chats: HashSet<&ChatId> = HashSet::new();
        let mut seen_terms: HashSet<&TerminalId> = HashSet::new();

        if let Some(entries) = self.workspace_tab_order.get(workspace_id) {
            for raw in entries {
                match WorkspaceTabRef::parse_order_key(raw) {
                    WorkspaceTabRef::Chat(id) => {
                        if let Some(chat) = self
                            .chats
                            .iter()
                            .find(|c| &c.workspace_id == workspace_id && c.chat_id == id)
                            && seen_chats.insert(&chat.chat_id)
                        {
                            ordered.push(WorkspaceTabRef::Chat(id));
                        }
                    }
                    WorkspaceTabRef::Terminal(id) => {
                        if let Some(term) = self.terminals.iter().find(|t| {
                            &t.workspace_id == workspace_id && t.is_workspace_tab() && t.id == id
                        }) && seen_terms.insert(&term.id)
                        {
                            ordered.push(WorkspaceTabRef::Terminal(id));
                        }
                    }
                }
            }
        }

        for chat in &self.chats {
            if &chat.workspace_id == workspace_id && seen_chats.insert(&chat.chat_id) {
                ordered.push(WorkspaceTabRef::Chat(chat.chat_id.clone()));
            }
        }

        for term in &self.terminals {
            if &term.workspace_id == workspace_id
                && term.is_workspace_tab()
                && seen_terms.insert(&term.id)
            {
                ordered.push(WorkspaceTabRef::Terminal(term.id.clone()));
            }
        }

        ordered
    }

    pub fn workspace_tab_order(&self) -> &BTreeMap<WorkspaceId, Vec<String>> {
        &self.workspace_tab_order
    }

    pub fn provider_by_id(&self, id: &ProviderId) -> Option<&ProviderConfig> {
        self.providers.iter().find(|provider| &provider.id == id)
    }

    pub fn is_workspace_collapsed(&self, workspace_id: &WorkspaceId) -> bool {
        self.collapsed_workspaces.contains(workspace_id)
    }

    pub fn can_go_back(&self) -> bool {
        self.nav_history.can_go_back()
    }

    pub fn can_go_forward(&self) -> bool {
        self.nav_history.can_go_forward()
    }

    pub fn shell_layout_slice(&self) -> ShellLayoutSlice {
        ShellLayoutSlice {
            sidebar_open: self.sidebar_open,
            sidebar_width_px: self.sidebar_width.round() as u32,
            active_surface: self.active_surface,
        }
    }

    pub fn topbar_slice(&self) -> TopbarSlice {
        let workspace_name = self.active_workspace().map(|ws| ws.name.clone());
        let active_chat = self.active_chat();
        let active_terminal = self.active_terminal().cloned();
        let merged_profiles = self.merged_terminal_profiles();

        let active_terminal_display_title = active_terminal
            .as_ref()
            .map(|term| term.display_title(&merged_profiles, "Terminal"));

        let active_terminal_profile_icon = active_terminal.as_ref().and_then(|term| {
            find_terminal_profile(&merged_profiles, term.profile_id.as_deref())
                .map(|profile| profile.icon)
        });

        let active_chat_drawer_open = active_chat
            .and_then(|chat| self.chat_drawer(&chat.chat_id))
            .is_some_and(TerminalSummary::is_drawer_open);

        TopbarSlice {
            sidebar_open: self.sidebar_open,
            sidebar_width_px: self.sidebar_width.round() as u32,
            workspace_id: self.active_workspace_id.clone(),
            workspace_name,
            chat_id: active_chat.map(|chat| chat.chat_id.clone()),
            chat_title: active_chat.map(|chat| chat.title.clone()),
            active_chat_hibernated: active_chat.is_some_and(|chat| chat.hibernated),
            active_chat_drawer_open,
            active_terminal,
            active_terminal_display_title,
            active_terminal_profile_icon,
            active_surface: self.active_surface,
            can_go_back: self.nav_history.can_go_back(),
            can_go_forward: self.nav_history.can_go_forward(),
        }
    }

    pub fn sidebar_slice(&self) -> SidebarSlice {
        let mut collapsed: Vec<WorkspaceId> = self.collapsed_workspaces.iter().cloned().collect();

        collapsed.sort_by(|left, right| left.as_str().cmp(right.as_str()));

        let providers: Vec<SidebarProviderSummary> = self
            .providers
            .iter()
            .map(|provider| SidebarProviderSummary {
                id: provider.id.clone(),
                name: provider.name.clone(),
                kind: provider.kind(),
                icon: provider.icon.clone(),
                accent_color: provider.accent_color.clone(),
                enabled: provider.enabled,
            })
            .collect();

        let terminals: Vec<TerminalSummary> = self
            .terminals
            .iter()
            .filter(|term| term.is_workspace_tab())
            .cloned()
            .collect();

        let terminal_profiles = self.merged_terminal_profiles();

        let default_terminal_profile_id = resolve_effective_default_profile(
            &terminal_profiles,
            self.preferences.terminal.default_profile_id.as_ref(),
        )
        .map(|profile| profile.id.clone());

        SidebarSlice {
            workspaces: self.workspaces.clone(),
            collapsed_workspaces: collapsed,
            chats: self.chats.clone(),
            terminals,
            workspace_tab_order: self.workspace_tab_order.clone(),
            providers,
            default_provider_id: self.preferences.default_provider_id.clone(),
            terminal_profiles,
            default_terminal_profile_id,
            active_workspace_id: self.active_workspace_id.clone(),
            active_chat_id: self.active_chat_id.clone(),
            active_terminal_id: self.active_terminal_id.clone(),
            active_surface: self.active_surface,
        }
    }

    pub fn active_content_slice(&self) -> ActiveContentSlice {
        let active_chat = self.active_chat().cloned();
        let active_terminal = self.active_terminal().cloned();

        let active_chat_drawer = active_chat
            .as_ref()
            .and_then(|chat| self.chat_drawer(&chat.chat_id))
            .cloned();

        let parent_chat = active_chat
            .as_ref()
            .and_then(|chat| chat.parent_chat_id.as_ref())
            .and_then(|parent_id| self.chats.iter().find(|chat| &chat.chat_id == parent_id));

        let parent_chat_available = parent_chat.is_some();
        let parent_chat_title = parent_chat.map(|chat| chat.title.clone());

        let provider_name = active_chat
            .as_ref()
            .and_then(|chat| self.provider_by_id(&chat.provider_id))
            .map(|provider| provider.name.clone());

        let active_chat_external_sync = if self.preferences.monitor_external_session_changes {
            active_chat
                .as_ref()
                .and_then(|chat| self.external_sync_statuses.get(&chat.chat_id))
                .cloned()
        } else {
            None
        };

        ActiveContentSlice {
            active_surface: self.active_surface,
            active_workspace: self.active_workspace().cloned(),
            active_chat,
            active_terminal,
            active_chat_drawer,
            terminal_drawer_height: self.terminal_drawer_height,
            terminal_prefs_revision: self.terminal_prefs_revision,
            active_chat_external_sync,
            monitor_external_session_changes: self.preferences.monitor_external_session_changes,
            parent_chat_title,
            parent_chat_available,
            provider_name,
            providers_revision: self.providers_revision,
            chat_width: self.preferences.chat_width,
            frame_rate_limit: self.preferences.frame_rate_limit,
            runtime_ready: self.runtime_ready,
            runtime_error: self.runtime_error.clone(),
            cached_background_views: self.background_views.len(),
        }
    }

    pub fn composer_prefs_slice(&self) -> ComposerPrefsSlice {
        ComposerPrefsSlice {
            send_shortcut: self.preferences.send_shortcut,
            busy_submit_behavior: self.preferences.busy_submit_behavior,
            codex_merge_skills_in_slash: self.preferences.codex_merge_skills_in_slash,
            chat_width: self.preferences.chat_width,
            providers: self.providers.clone(),
        }
    }

    pub fn status_bar_prefs_slice(&self) -> StatusBarPrefsSlice {
        StatusBarPrefsSlice {
            items: normalize_status_bar_items(&self.preferences.status_bar_items),
            chat_width: self.preferences.chat_width,
        }
    }

    pub fn mark_runtime_ready(&mut self, outcome: Result<(), String>, cx: &mut Context<Self>) {
        match outcome {
            Ok(()) => {
                self.runtime_ready = true;
                self.runtime_error = None;
            }
            Err(message) => {
                self.runtime_ready = false;
                self.runtime_error = Some(message);
            }
        }

        self.notify_if_visible(cx);
    }

    pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.window_visible == visible {
            return;
        }

        self.window_visible = visible;

        self.sync_stream_coalesce();

        if visible {
            self.clear_foreground_chat_unread();

            cx.notify();
        }
    }

    pub fn set_window_active(&mut self, active: bool, cx: &mut Context<Self>) {
        self.window_active = active;

        if active && self.clear_foreground_chat_unread() {
            self.notify_if_visible(cx);
        }
    }

    fn clear_foreground_chat_unread(&mut self) -> bool {
        if !self.window_visible
            || !self.window_active
            || self.active_surface != ActiveSurface::Workspace
            || self.active_terminal_id.is_some()
        {
            return false;
        }

        let Some(active_chat_id) = self.active_chat_id.as_ref() else {
            return false;
        };

        #[cfg(not(test))]
        dismiss_os_notification(active_chat_id);

        let Some(chat) = self
            .chats
            .iter_mut()
            .find(|chat| &chat.chat_id == active_chat_id)
        else {
            return false;
        };

        if !chat.activity.has_unread {
            return false;
        }

        chat.activity.has_unread = false;

        true
    }

    #[cfg(test)]
    pub fn set_notification_sink_for_test(&mut self, sink: Option<DesktopNotificationSink>) {
        self.notification_sink = sink;
    }

    pub fn set_display_refresh_interval(
        &mut self,
        interval: Option<Duration>,
        cx: &mut Context<Self>,
    ) {
        if self.display_refresh_interval == interval {
            return;
        }

        self.display_refresh_interval = interval;

        self.sync_stream_coalesce();
        self.notify_if_visible(cx);
    }

    fn sync_stream_coalesce(&self) {
        let coalesce_ms = self
            .preferences
            .frame_rate_limit
            .effective_coalesce_ms(self.window_visible, self.display_refresh_interval);

        self.bridge.set_stream_coalesce_ms(coalesce_ms);
    }

    pub fn set_system_appearance(&mut self, appearance: WindowAppearance, cx: &mut Context<Self>) {
        if self.system_appearance == appearance {
            return;
        }

        self.system_appearance = appearance;

        self.apply_theme(cx);
        self.notify_if_visible(cx);
    }

    pub fn resolved_appearance(&self) -> ThemeAppearance {
        match self.preferences.theme {
            ThemePreference::System => {
                if is_dark_window(self.system_appearance) {
                    ThemeAppearance::Dark
                } else {
                    ThemeAppearance::Light
                }
            }
            ThemePreference::Light => ThemeAppearance::Light,
            ThemePreference::Dark => ThemeAppearance::Dark,
        }
    }

    pub fn resolved_locale(&self) -> ResolvedLocale {
        match self.preferences.locale {
            LocalePreference::System => self.system_locale,
            LocalePreference::En => ResolvedLocale::En,
            LocalePreference::ZhCn => ResolvedLocale::ZhCn,
        }
    }

    pub fn busy_chat_count(&self) -> usize {
        self.chats.iter().filter(|chat| is_chat_busy(chat)).count()
    }

    pub fn busy_terminal_count(&self) -> usize {
        self.terminals
            .iter()
            .filter(|term| term.is_busy_or_spawning())
            .count()
    }

    pub fn busy_tab_count(&self) -> usize {
        self.busy_chat_count() + self.busy_terminal_count()
    }

    pub fn set_window_bounds(&mut self, bounds: PersistedWindowBounds) {
        if self.window_bounds == Some(bounds) {
            return;
        }

        self.window_bounds = Some(bounds);

        self.persist_desktop_ui(DesktopUiStatePatch {
            window_bounds: Some(Some(bounds)),
            ..DesktopUiStatePatch::default()
        });
    }

    #[cfg(test)]
    pub(crate) fn set_system_locale_for_test(
        &mut self,
        locale: ResolvedLocale,
        cx: &mut Context<Self>,
    ) {
        self.system_locale = locale;

        self.apply_locale(cx);
        self.notify_if_visible(cx);
    }

    pub fn apply_theme(&self, cx: &mut App) {
        let appearance = self.resolved_appearance();

        let theme_id = match appearance {
            ThemeAppearance::Light => self.preferences.light_theme_id.as_str(),
            ThemeAppearance::Dark => self.preferences.dark_theme_id.as_str(),
        };

        let builtins = builtin_themes();

        let selected = self
            .custom_themes
            .iter()
            .find(|theme| theme.id.as_str() == theme_id)
            .or_else(|| builtins.iter().find(|theme| theme.id.as_str() == theme_id))
            .unwrap_or(&builtins[0]);

        let motion = MotionConfig::new(self.preferences.reduce_motion);

        let typography = TypographyScale::new(
            self.preferences.font_size,
            self.preferences.transcript_font_size,
            self.preferences.terminal.font_size,
            self.preferences.terminal.line_height,
        );

        let resolved = resolve_theme_from_file(
            selected,
            appearance,
            self.contrast,
            self.preferences.accent_color.as_deref(),
            self.preferences.diff_palette,
            motion,
            typography,
        )
        .with_default_font_families(
            self.default_ui_font_family.clone(),
            self.default_mono_font_family.clone(),
        )
        .with_ui_font_family(self.preferences.ui_font_family.as_deref())
        .with_mono_font_family(self.preferences.mono_font_family.as_deref())
        .with_chat_font_family(self.preferences.chat_font_family.as_deref())
        .with_code_theme(Some(self.preferences.code_theme.as_str()));

        cx.set_text_rendering_mode(text_rendering_mode_for_antialiasing(
            self.preferences.font_antialiasing,
        ));

        cx.set_global(resolved);
    }

    pub fn default_ui_font_family(&self) -> &SharedString {
        &self.default_ui_font_family
    }

    pub fn default_mono_font_family(&self) -> &SharedString {
        &self.default_mono_font_family
    }

    pub fn apply_locale(&self, cx: &mut App) {
        UiLocale::set(cx, self.resolved_locale());
        sync_ui_labels(cx);
        refresh_app_menus(cx);
    }

    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;

        self.persist_desktop_ui(DesktopUiStatePatch {
            sidebar_collapsed: Some(!self.sidebar_open),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_sidebar_width_live(&mut self, width: f32, cx: &mut Context<Self>) {
        let clamped = clamp_sidebar_width(width);

        if (self.sidebar_width - clamped).abs() < 0.5 {
            return;
        }

        self.sidebar_width = clamped;

        self.notify_if_visible(cx);
    }

    pub fn commit_sidebar_width(&mut self, width: f32, cx: &mut Context<Self>) {
        let clamped = clamp_sidebar_width(width);

        self.sidebar_width = clamped;

        self.persist_desktop_ui(DesktopUiStatePatch {
            sidebar_width: Some(clamped.round() as u32),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn toggle_workspace_collapsed(
        &mut self,
        workspace_id: &WorkspaceId,
        cx: &mut Context<Self>,
    ) {
        if !self.collapsed_workspaces.remove(workspace_id) {
            self.collapsed_workspaces.insert(workspace_id.clone());
        }

        let collapsed_ids: Vec<WorkspaceId> = self.collapsed_workspaces.iter().cloned().collect();

        self.persist_desktop_ui(DesktopUiStatePatch {
            collapsed_workspace_ids: Some(collapsed_ids),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_surface(&mut self, surface: ActiveSurface, cx: &mut Context<Self>) {
        if self.active_surface == surface {
            return;
        }

        self.active_surface = surface;

        if surface == ActiveSurface::Workspace {
            self.clear_foreground_chat_unread();
        }

        self.nav_history.push(self.current_nav_target());
        self.notify_if_visible(cx);
    }

    pub fn open_directory_from_shell(
        &mut self,
        path: &Path,
        cx: &mut Context<Self>,
    ) -> Result<WorkspaceConfig> {
        let normalized_target = normalize_workspace_path_key(&path.to_string_lossy());

        if let Some(existing) = self
            .workspaces
            .iter()
            .find(|ws| normalize_workspace_path_key(&ws.root_path) == normalized_target)
            .cloned()
        {
            self.select_workspace(&existing.id, cx);

            return Ok(existing);
        }

        self.add_workspace_with_mode(path.to_string_lossy().into_owned(), None, true, cx)
    }

    pub fn open_permanent_directory(
        &mut self,
        path: &Path,
        cx: &mut Context<Self>,
    ) -> Result<WorkspaceConfig> {
        self.add_workspace(path.to_string_lossy().into_owned(), None, cx)
    }

    pub fn activate_workspace(
        &mut self,
        workspace_id: &WorkspaceId,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        let Some(index) = self.workspaces.iter().position(|ws| &ws.id == workspace_id) else {
            bail!("workspace not found");
        };

        if !self.workspaces[index].temporary {
            return Ok(false);
        }

        let now = now_ms();

        self.bridge.activate_workspace(workspace_id, now)?;

        self.workspaces[index].temporary = false;
        self.workspaces[index].updated_at_ms = now;

        self.notify_if_visible(cx);

        Ok(true)
    }

    pub fn add_workspace(
        &mut self,
        raw_root_path: String,
        raw_name: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<WorkspaceConfig> {
        self.add_workspace_with_mode(raw_root_path, raw_name, false, cx)
    }

    fn add_workspace_with_mode(
        &mut self,
        raw_root_path: String,
        raw_name: Option<String>,
        temporary: bool,
        cx: &mut Context<Self>,
    ) -> Result<WorkspaceConfig> {
        let trimmed_path = raw_root_path.trim().to_string();

        if trimmed_path.is_empty() {
            bail!("workspace path must not be empty");
        }

        let normalized_target = normalize_workspace_path_key(&trimmed_path);

        if let Some(existing_idx) = self
            .workspaces
            .iter()
            .position(|ws| normalize_workspace_path_key(&ws.root_path) == normalized_target)
        {
            let existing_id = self.workspaces[existing_idx].id.clone();

            if !temporary && self.workspaces[existing_idx].temporary {
                let now = now_ms();

                self.bridge.activate_workspace(&existing_id, now)?;

                self.workspaces[existing_idx].temporary = false;
                self.workspaces[existing_idx].updated_at_ms = now;
            }

            let existing = self.workspaces[existing_idx].clone();

            self.select_workspace(&existing.id, cx);

            return Ok(existing);
        }

        let derived_name = raw_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                Path::new(&trimmed_path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or("Workspace")
                    .to_string()
            });

        let now = now_ms();

        let workspace = WorkspaceConfig {
            id: WorkspaceId::from(Uuid::new_v4().to_string()),
            name: derived_name,
            root_path: trimmed_path,
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: None,
            temporary,
            created_at_ms: now,
            updated_at_ms: now,
        };

        self.bridge.upsert_workspace(&workspace)?;
        self.workspaces.push(workspace.clone());

        self.active_workspace_id = Some(workspace.id.clone());
        self.active_chat_id = None;
        self.active_terminal_id = None;
        self.active_surface = ActiveSurface::Workspace;

        self.nav_history.push(self.current_nav_target());

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(Some(workspace.id.clone())),
            active_chat_id: Some(None),
            active_terminal_id: Some(None),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);

        Ok(workspace)
    }

    pub fn delete_workspace(
        &mut self,
        workspace_id: &WorkspaceId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let removed_terminal_ids: Vec<TerminalId> = self
            .terminals
            .iter()
            .filter(|term| &term.workspace_id == workspace_id)
            .map(|term| term.id.clone())
            .collect();

        if let Some(registry) = self.bridge.terminal_registry() {
            for term_id in &removed_terminal_ids {
                registry.remove_and_shutdown(term_id);
            }
        }

        let deleted_chat_ids = self.bridge.delete_workspace(workspace_id)?;

        self.workspaces.retain(|ws| &ws.id != workspace_id);
        self.collapsed_workspaces.remove(workspace_id);
        self.workspace_tab_order.remove(workspace_id);

        self.repo_script_trusts
            .retain(|record| &record.workspace_id != workspace_id);

        self.chats.retain(|chat| &chat.workspace_id != workspace_id);

        self.terminals
            .retain(|term| &term.workspace_id != workspace_id);

        for chat_id in &deleted_chat_ids {
            self.background_views.remove(chat_id);
            self.nav_history.remove_chat(chat_id);
        }

        for term_id in &removed_terminal_ids {
            self.nav_history.remove_terminal(term_id);
        }

        self.nav_history.remove_workspace(workspace_id);

        if self.active_workspace_id.as_ref() == Some(workspace_id) {
            self.active_workspace_id = self.workspaces.first().map(|ws| ws.id.clone());
            self.active_terminal_id = None;

            self.active_chat_id = self.active_workspace_id.as_ref().and_then(|ws_id| {
                self.chats
                    .iter()
                    .find(|chat| &chat.workspace_id == ws_id)
                    .map(|chat| chat.chat_id.clone())
            });

            if self.active_chat_id.is_none() {
                self.active_terminal_id = self.active_workspace_id.as_ref().and_then(|ws_id| {
                    self.terminals
                        .iter()
                        .find(|term| &term.workspace_id == ws_id && term.is_workspace_tab())
                        .map(|term| term.id.clone())
                });
            }
        }

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(self.active_workspace_id.clone()),
            active_chat_id: Some(self.active_chat_id.clone()),
            active_terminal_id: Some(self.active_terminal_id.clone()),
            collapsed_workspace_ids: Some(self.collapsed_workspaces.iter().cloned().collect()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);

        Ok(())
    }

    pub fn reorder_workspace(
        &mut self,
        source_id: &WorkspaceId,
        target_id: &WorkspaceId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        if source_id == target_id {
            return Ok(());
        }

        let Some(src_idx) = self.workspaces.iter().position(|ws| &ws.id == source_id) else {
            return Ok(());
        };

        let Some(dst_idx) = self.workspaces.iter().position(|ws| &ws.id == target_id) else {
            return Ok(());
        };

        let moved = self.workspaces.remove(src_idx);

        self.workspaces.insert(dst_idx, moved);

        let ordered_ids: Vec<WorkspaceId> =
            self.workspaces.iter().map(|ws| ws.id.clone()).collect();

        self.bridge.reorder_workspaces(&ordered_ids)?;

        self.notify_if_visible(cx);

        Ok(())
    }

    pub fn reorder_chat_in_workspace(
        &mut self,
        workspace_id: &WorkspaceId,
        source_chat_id: &ChatId,
        target_chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) {
        self.reorder_workspace_tab(
            workspace_id,
            &WorkspaceTabRef::Chat(source_chat_id.clone()),
            &WorkspaceTabRef::Chat(target_chat_id.clone()),
            cx,
        );
    }

    pub fn select_workspace(&mut self, workspace_id: &WorkspaceId, cx: &mut Context<Self>) {
        if !self.workspaces.iter().any(|ws| &ws.id == workspace_id) {
            return;
        }

        let first_tab = self.workspace_tabs(workspace_id).into_iter().next();

        self.active_workspace_id = Some(workspace_id.clone());
        self.active_surface = ActiveSurface::Workspace;

        match first_tab {
            Some(WorkspaceTabRef::Chat(chat_id)) => {
                self.active_chat_id = Some(chat_id.clone());
                self.active_terminal_id = None;
                self.last_evicted_chat_id = self.background_views.touch(chat_id);

                self.clear_foreground_chat_unread();
            }
            Some(WorkspaceTabRef::Terminal(term_id)) => {
                self.active_chat_id = None;
                self.active_terminal_id = Some(term_id);
            }
            None => {
                self.active_chat_id = None;
                self.active_terminal_id = None;
            }
        }

        self.nav_history.push(self.current_nav_target());

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(self.active_workspace_id.clone()),
            active_chat_id: Some(self.active_chat_id.clone()),
            active_terminal_id: Some(self.active_terminal_id.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn select_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let Some(workspace_id) = self
            .chats
            .iter()
            .find(|chat| &chat.chat_id == chat_id)
            .map(|chat| chat.workspace_id.clone())
        else {
            return;
        };

        let same_target = self.active_surface == ActiveSurface::Workspace
            && self.active_chat_id.as_ref() == Some(chat_id)
            && self.active_terminal_id.is_none();

        if same_target {
            self.mark_chat_read(chat_id, cx);

            return;
        }

        self.active_workspace_id = Some(workspace_id.clone());
        self.active_chat_id = Some(chat_id.clone());
        self.active_terminal_id = None;
        self.active_surface = ActiveSurface::Workspace;
        self.last_evicted_chat_id = self.background_views.touch(chat_id.clone());

        if let Some(chat) = self.chats.iter_mut().find(|c| &c.chat_id == chat_id) {
            chat.activity.has_unread = false;
        }

        #[cfg(not(test))]
        dismiss_os_notification(chat_id);

        self.nav_history.push(self.current_nav_target());

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(Some(workspace_id)),
            active_chat_id: Some(Some(chat_id.clone())),
            active_terminal_id: Some(None),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn create_chat(
        &mut self,
        workspace_id: Option<WorkspaceId>,
        provider_id: Option<ProviderId>,
        title: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<ChatSummary> {
        let workspace = workspace_id
            .as_ref()
            .and_then(|id| self.workspaces.iter().find(|ws| &ws.id == id))
            .or_else(|| self.active_workspace())
            .or_else(|| self.workspaces.first())
            .cloned()
            .context("add a workspace before creating a conversation")?;

        let provider = provider_id
            .as_ref()
            .and_then(|id| self.provider_by_id(id))
            .or_else(|| self.default_provider_for_workspace(&workspace))
            .cloned()
            .context("no provider configured")?;

        let record = self.bridge.create_local_chat(
            &workspace.id,
            &provider,
            workspace.root_path.clone(),
            title,
        )?;

        let summary = ChatSummary::from(record);

        self.chats.insert(0, summary.clone());
        self.collapsed_workspaces.remove(&workspace.id);
        self.prepend_workspace_tab_key(&workspace.id, chat_tab_order_key(&summary.chat_id));

        self.active_workspace_id = Some(workspace.id.clone());
        self.active_chat_id = Some(summary.chat_id.clone());
        self.active_terminal_id = None;
        self.active_surface = ActiveSurface::Workspace;
        self.last_evicted_chat_id = self.background_views.touch(summary.chat_id.clone());

        self.nav_history.push(self.current_nav_target());

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(Some(workspace.id)),
            active_chat_id: Some(Some(summary.chat_id.clone())),
            active_terminal_id: Some(None),
            collapsed_workspace_ids: Some(self.collapsed_workspaces.iter().cloned().collect()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);

        Ok(summary)
    }

    pub fn rename_chat(
        &mut self,
        chat_id: &ChatId,
        raw_title: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let updated = self.bridge.rename_chat(chat_id, raw_title)?;

        let Some(record) = updated else {
            bail!("conversation not found");
        };

        if let Some(slot) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id) {
            slot.title = record.effective_title().to_string();
            slot.updated_at_ms = record.updated_at_ms;
        }

        self.notify_if_visible(cx);

        Ok(())
    }

    pub fn fork_chat(
        &mut self,
        source_chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) -> Result<ChatSummary> {
        self.fork_chat_from_turn(source_chat_id, None, cx)
    }

    pub fn fork_chat_from_turn(
        &mut self,
        source_chat_id: &ChatId,
        up_to_turn: Option<u32>,
        cx: &mut Context<Self>,
    ) -> Result<ChatSummary> {
        let forked = self
            .bridge
            .fork_local_chat(source_chat_id, None, up_to_turn)?;

        let summary = ChatSummary::from(forked);

        self.chats.insert(0, summary.clone());
        self.collapsed_workspaces.remove(&summary.workspace_id);
        self.prepend_workspace_tab_key(&summary.workspace_id, chat_tab_order_key(&summary.chat_id));

        self.active_workspace_id = Some(summary.workspace_id.clone());
        self.active_chat_id = Some(summary.chat_id.clone());
        self.active_terminal_id = None;
        self.active_surface = ActiveSurface::Workspace;
        self.last_evicted_chat_id = self.background_views.touch(summary.chat_id.clone());

        self.nav_history.push(self.current_nav_target());

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(Some(summary.workspace_id.clone())),
            active_chat_id: Some(Some(summary.chat_id.clone())),
            active_terminal_id: Some(None),
            collapsed_workspace_ids: Some(self.collapsed_workspaces.iter().cloned().collect()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);

        Ok(summary)
    }

    pub fn hibernate_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        self.bridge.hibernate_chat(chat_id, cx);
        self.background_views.remove(chat_id);

        let mut changed = false;

        if let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id)
            && (!chat.hibernated || chat.phase != ChatPhase::Idle)
        {
            chat.hibernated = true;
            chat.phase = ChatPhase::Idle;
            changed = true;
        }

        // Hibernating a chat also hibernates its bound terminal drawer while preserving `open`.
        if self.hibernate_chat_drawer_inner(chat_id) {
            changed = true;
        }

        if changed {
            self.notify_if_visible(cx);
        }
    }

    pub fn resume_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let mut found_workspace = None;

        let saved_options = self.bridge.chat_saved_options(chat_id);

        if let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id) {
            chat.hibernated = false;

            if let Some((last_mode_id, last_model_id, last_thought_level)) = saved_options {
                chat.last_mode_id = last_mode_id;
                chat.last_model_id = last_model_id;
                chat.last_thought_level = last_thought_level;
            }

            found_workspace = Some(chat.workspace_id.clone());
        }

        let Some(workspace_id) = found_workspace else {
            return;
        };

        self.bridge.mark_chat_resumed(chat_id);
        self.resume_chat_drawer_inner(chat_id);

        self.active_workspace_id = Some(workspace_id.clone());
        self.active_chat_id = Some(chat_id.clone());
        self.active_terminal_id = None;
        self.active_surface = ActiveSurface::Workspace;
        self.last_evicted_chat_id = self.background_views.touch(chat_id.clone());

        if let Some(chat) = self.chats.iter_mut().find(|c| &c.chat_id == chat_id) {
            chat.activity.has_unread = false;
        }

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(Some(workspace_id)),
            active_chat_id: Some(Some(chat_id.clone())),
            active_terminal_id: Some(None),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);
    }

    /// Resets a conversation in place inside the sidebar tab list, preserving tab order,
    /// provider, and any bound bottom terminal drawer (zero PTY restart).
    pub fn reset_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> Result<ChatSummary> {
        let provider = self
            .chats
            .iter()
            .find(|chat| &chat.chat_id == chat_id)
            .and_then(|chat| self.provider_by_id(&chat.provider_id))
            .or_else(|| self.default_provider())
            .cloned()
            .context("no provider configured")?;

        let record = self.bridge.reset_local_chat(chat_id, &provider, cx)?;
        let summary = ChatSummary::from(record);

        if let Some(pos) = self.chats.iter().position(|chat| &chat.chat_id == chat_id) {
            self.chats[pos] = summary.clone();
        } else {
            self.chats.insert(0, summary.clone());
        }

        // Preserve any bound bottom terminal drawer across `/new` and `/clear` resets.
        let _ = self.bridge.rebind_chat_drawer(chat_id, &summary.chat_id);

        for term in &mut self.terminals {
            if let TerminalPlacement::ChatDrawer {
                chat_id: bound_id, ..
            } = &mut term.placement
                && bound_id == chat_id
            {
                *bound_id = summary.chat_id.clone();
                term.updated_at_ms = now_ms();
            }
        }

        self.replace_workspace_tab_key(
            &summary.workspace_id,
            &chat_tab_order_key(chat_id),
            chat_tab_order_key(&summary.chat_id),
        );

        self.background_views.remove(chat_id);
        self.nav_history.replace_chat(chat_id, &summary.chat_id);
        self.sync_workspace_tab_order_for(&summary.workspace_id);

        if self.active_chat_id.as_ref() == Some(chat_id)
            || (self.active_chat_id.is_none() && self.active_terminal_id.is_none())
        {
            self.active_workspace_id = Some(summary.workspace_id.clone());
            self.active_chat_id = Some(summary.chat_id.clone());
            self.active_terminal_id = None;
            self.active_surface = ActiveSurface::Workspace;
            self.last_evicted_chat_id = self.background_views.touch(summary.chat_id.clone());
        }

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(self.active_workspace_id.clone()),
            active_chat_id: Some(self.active_chat_id.clone()),
            active_terminal_id: Some(self.active_terminal_id.clone()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);

        Ok(summary)
    }

    pub fn hibernate_workspace_chats(
        &mut self,
        workspace_id: &WorkspaceId,
        cx: &mut Context<Self>,
    ) -> usize {
        let target_ids: Vec<ChatId> = self
            .chats
            .iter()
            .filter(|chat| &chat.workspace_id == workspace_id && !chat.hibernated)
            .map(|chat| chat.chat_id.clone())
            .collect();

        let target_term_ids: Vec<TerminalId> = self
            .terminals
            .iter()
            .filter(|term| &term.workspace_id == workspace_id && !term.hibernated)
            .map(|term| term.id.clone())
            .collect();

        if target_ids.is_empty() && target_term_ids.is_empty() {
            return 0;
        }

        for chat_id in &target_ids {
            self.bridge.hibernate_chat(chat_id, cx);
            self.background_views.remove(chat_id);

            if let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id) {
                chat.hibernated = true;
                chat.phase = ChatPhase::Idle;
            }
        }

        let mut hibernated_tabs = target_ids.len();

        for term_id in &target_term_ids {
            let is_tab = self
                .terminals
                .iter()
                .find(|term| &term.id == term_id)
                .is_some_and(TerminalSummary::is_workspace_tab);

            self.hibernate_terminal_inner(term_id);

            if is_tab {
                hibernated_tabs += 1;
            }
        }

        self.notify_if_visible(cx);

        hibernated_tabs
    }

    pub fn close_chat_tab(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> Result<()> {
        self.bridge.close_chat_tab(chat_id, cx)?;
        self.remove_open_chat_from_shell(chat_id);

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(self.active_workspace_id.clone()),
            active_chat_id: Some(self.active_chat_id.clone()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);

        Ok(())
    }

    pub fn close_workspace_tabs(
        &mut self,
        workspace_id: &WorkspaceId,
        cx: &mut Context<Self>,
    ) -> Result<usize> {
        let target_ids: Vec<ChatId> = self
            .chats
            .iter()
            .filter(|chat| &chat.workspace_id == workspace_id)
            .map(|chat| chat.chat_id.clone())
            .collect();

        let target_term_ids: Vec<TerminalId> = self
            .terminals
            .iter()
            .filter(|term| &term.workspace_id == workspace_id && term.is_workspace_tab())
            .map(|term| term.id.clone())
            .collect();

        if target_ids.is_empty() && target_term_ids.is_empty() {
            return Ok(0);
        }

        for chat_id in &target_ids {
            self.bridge.close_chat_tab(chat_id, cx)?;
            self.remove_open_chat_from_shell(chat_id);
        }

        for term_id in &target_term_ids {
            self.remove_terminal_from_shell(term_id)?;
        }

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(self.active_workspace_id.clone()),
            active_chat_id: Some(self.active_chat_id.clone()),
            active_terminal_id: Some(self.active_terminal_id.clone()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);

        Ok(target_ids.len() + target_term_ids.len())
    }

    pub fn archive_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> Result<()> {
        self.bridge.archive_chat(chat_id, cx)?;
        self.remove_open_chat_from_shell(chat_id);

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(self.active_workspace_id.clone()),
            active_chat_id: Some(self.active_chat_id.clone()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);

        Ok(())
    }

    /// Activates an existing open chat or reopens a previously closed/archived conversation from SQLite.
    pub fn resume_saved_chat(
        &mut self,
        chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) -> Result<ChatSummary> {
        self.reopen_chat_from_history(chat_id, cx)
    }

    pub fn reopen_chat_from_history(
        &mut self,
        chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) -> Result<ChatSummary> {
        if let Some(existing) = self
            .chats
            .iter()
            .find(|chat| &chat.chat_id == chat_id)
            .cloned()
        {
            if existing.hibernated {
                self.resume_chat(chat_id, cx);
            } else {
                self.select_chat(chat_id, cx);
            }

            return Ok(existing);
        }

        let record = self
            .bridge
            .reopen_chat_tab(chat_id)?
            .context("conversation not found")?;

        let summary = ChatSummary::from(record);

        self.chats.insert(0, summary.clone());
        self.collapsed_workspaces.remove(&summary.workspace_id);
        self.prepend_workspace_tab_key(&summary.workspace_id, chat_tab_order_key(&summary.chat_id));

        self.active_workspace_id = Some(summary.workspace_id.clone());
        self.active_chat_id = Some(summary.chat_id.clone());
        self.active_terminal_id = None;
        self.active_surface = ActiveSurface::Workspace;
        self.last_evicted_chat_id = self.background_views.touch(summary.chat_id.clone());

        self.nav_history.push(self.current_nav_target());

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(Some(summary.workspace_id.clone())),
            active_chat_id: Some(Some(summary.chat_id.clone())),
            active_terminal_id: Some(None),
            collapsed_workspace_ids: Some(self.collapsed_workspaces.iter().cloned().collect()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);

        Ok(summary)
    }

    pub fn delete_chat(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> Result<()> {
        self.bridge.delete_chat_record(chat_id, cx)?;
        self.remove_open_chat_from_shell(chat_id);

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(self.active_workspace_id.clone()),
            active_chat_id: Some(self.active_chat_id.clone()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);

        Ok(())
    }

    pub fn set_chat_external_update(
        &mut self,
        chat_id: &ChatId,
        has_update: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id) else {
            return;
        };

        if chat.has_external_update == has_update {
            return;
        }

        chat.has_external_update = has_update;

        self.notify_if_visible(cx);
    }

    pub fn external_sync_status(&self, chat_id: &ChatId) -> Option<&ExternalChatSyncStatus> {
        self.external_sync_statuses.get(chat_id)
    }

    pub fn open_awake_chat_ids(&self) -> Vec<ChatId> {
        self.chats
            .iter()
            .filter(|chat| !chat.hibernated)
            .map(|chat| chat.chat_id.clone())
            .collect()
    }

    /// Merges background External Sync disk status checks into store state with diff guarding.
    pub fn apply_external_sync_statuses(
        &mut self,
        statuses: Vec<ExternalChatSyncStatus>,
        cx: &mut Context<Self>,
    ) {
        if !self.preferences.monitor_external_session_changes {
            return;
        }

        let mut changed = false;

        for status in statuses {
            let chat_id = status.chat_id.clone();
            let has_update = status.status == ExternalChatSyncState::Modified;

            let prev = self.external_sync_statuses.get(&chat_id);

            if prev != Some(&status) {
                self.external_sync_statuses.insert(chat_id.clone(), status);

                changed = true;
            }

            if let Some(chat) = self.chats.iter_mut().find(|chat| chat.chat_id == chat_id)
                && chat.has_external_update != has_update
            {
                chat.has_external_update = has_update;
                changed = true;
            }
        }

        if changed {
            self.notify_if_visible(cx);
        }
    }

    /// Clears a stale `Modified` external sync banner and sidebar dot when a local turn starts.
    pub fn clear_external_sync_modified(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let mut changed = false;

        if let Some(status) = self.external_sync_statuses.get_mut(chat_id)
            && status.status == ExternalChatSyncState::Modified
        {
            status.status = ExternalChatSyncState::UpToDate;
            status.size_delta_bytes = Some(0);
            changed = true;
        }

        if let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id)
            && chat.has_external_update
        {
            chat.has_external_update = false;
            changed = true;
        }

        if changed {
            self.notify_if_visible(cx);
        }
    }

    /// Integrates open external chat records into the shell list and optionally activates one.
    pub fn integrate_imported_chats(
        &mut self,
        records: Vec<ChatRecord>,
        activate_chat_id: Option<&ChatId>,
        cx: &mut Context<Self>,
    ) {
        let open_records: Vec<ChatRecord> = records
            .into_iter()
            .filter(|record| record.lifecycle == ChatLifecycle::Open)
            .collect();

        if open_records.is_empty() && activate_chat_id.is_none() {
            return;
        }

        let mut affected_workspaces = HashSet::new();

        for record in open_records {
            let summary = ChatSummary::from(record);

            affected_workspaces.insert(summary.workspace_id.clone());
            self.external_sync_statuses.remove(&summary.chat_id);

            if let Some(existing) = self
                .chats
                .iter_mut()
                .find(|chat| chat.chat_id == summary.chat_id)
            {
                existing.title = summary.title;
                existing.provider_id = summary.provider_id;
                existing.provider_kind = summary.provider_kind;
                existing.hibernated = summary.hibernated;
                existing.has_external_update = false;
                existing.updated_at_ms = summary.updated_at_ms;
            } else {
                self.collapsed_workspaces.remove(&summary.workspace_id);
                self.chats.insert(0, summary);
            }
        }

        for ws_id in affected_workspaces {
            self.sync_workspace_tab_order_for(&ws_id);
        }

        if let Some(target_id) = activate_chat_id
            && let Some(target) = self
                .chats
                .iter()
                .find(|chat| &chat.chat_id == target_id)
                .cloned()
        {
            self.collapsed_workspaces.remove(&target.workspace_id);

            self.active_workspace_id = Some(target.workspace_id.clone());
            self.active_chat_id = Some(target.chat_id.clone());
            self.active_terminal_id = None;
            self.active_surface = ActiveSurface::Workspace;
            self.last_evicted_chat_id = self.background_views.touch(target.chat_id.clone());

            self.nav_history.push(self.current_nav_target());
        }

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(self.active_workspace_id.clone()),
            active_chat_id: Some(self.active_chat_id.clone()),
            active_terminal_id: Some(self.active_terminal_id.clone()),
            collapsed_workspace_ids: Some(self.collapsed_workspaces.iter().cloned().collect()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_confirm_before_close_tab(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.preferences.confirm_before_close_tab == enabled {
            return;
        }

        self.preferences.confirm_before_close_tab = enabled;

        self.persist_preferences(AppPreferencesPatch {
            confirm_before_close_tab: Some(enabled),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_confirm_before_close_window(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.preferences.confirm_before_close_window == enabled {
            return;
        }

        self.preferences.confirm_before_close_window = enabled;

        self.persist_preferences(AppPreferencesPatch {
            confirm_before_close_window: Some(enabled),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_auto_check_updates(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.preferences.auto_check_updates == enabled {
            return;
        }

        self.preferences.auto_check_updates = enabled;

        self.persist_preferences(AppPreferencesPatch {
            auto_check_updates: Some(enabled),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_update_channel(&mut self, channel: UpdateChannel, cx: &mut Context<Self>) {
        if self.preferences.update_channel == channel {
            return;
        }

        self.preferences.update_channel = channel;

        self.persist_preferences(AppPreferencesPatch {
            update_channel: Some(channel),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);
    }

    fn remove_open_chat_from_shell(&mut self, chat_id: &ChatId) {
        let workspace_id = self
            .chats
            .iter()
            .find(|chat| &chat.chat_id == chat_id)
            .map(|chat| chat.workspace_id.clone());

        // Destroy any bound terminal drawer when a chat tab is closed, archived, or deleted.
        let drawer_ids: Vec<TerminalId> = self
            .terminals
            .iter()
            .filter(|term| term.drawer_chat_id() == Some(chat_id))
            .map(|term| term.id.clone())
            .collect();

        for drawer_id in drawer_ids {
            if let Some(registry) = self.bridge.terminal_registry() {
                registry.remove_and_shutdown(&drawer_id);
            }

            let _ = self.bridge.delete_terminal(&drawer_id);

            self.terminals.retain(|term| term.id != drawer_id);
        }

        self.chats.retain(|chat| &chat.chat_id != chat_id);
        self.external_sync_statuses.remove(chat_id);
        self.background_views.remove(chat_id);
        self.nav_history.remove_chat(chat_id);

        if let Some(ws_id) = &workspace_id {
            self.sync_workspace_tab_order_for(ws_id);
        }

        if self.active_chat_id.as_ref() == Some(chat_id) {
            self.select_replacement_tab_after_close(workspace_id.as_ref());
        }
    }

    fn prepend_workspace_tab_key(&mut self, workspace_id: &WorkspaceId, key: String) {
        let entry = self
            .workspace_tab_order
            .entry(workspace_id.clone())
            .or_default();

        entry.retain(|item| item != &key);
        entry.insert(0, key);
        self.sync_workspace_tab_order_for(workspace_id);
    }

    fn replace_workspace_tab_key(
        &mut self,
        workspace_id: &WorkspaceId,
        old_key: &str,
        new_key: String,
    ) {
        if let Some(entries) = self.workspace_tab_order.get_mut(workspace_id)
            && let Some(slot) = entries.iter_mut().find(|item| item.as_str() == old_key)
        {
            *slot = new_key;
        }
    }

    fn sync_workspace_tab_order_for(&mut self, workspace_id: &WorkspaceId) {
        let valid_chat_keys: Vec<String> = self
            .chats
            .iter()
            .filter(|chat| &chat.workspace_id == workspace_id)
            .map(|chat| chat_tab_order_key(&chat.chat_id))
            .collect();

        let valid_term_keys: Vec<String> = self
            .terminals
            .iter()
            .filter(|term| &term.workspace_id == workspace_id && term.is_workspace_tab())
            .map(|term| terminal_tab_order_key(&term.id))
            .collect();

        let valid_set: HashSet<&str> = valid_chat_keys
            .iter()
            .chain(valid_term_keys.iter())
            .map(String::as_str)
            .collect();

        let existing = self
            .workspace_tab_order
            .get(workspace_id)
            .cloned()
            .unwrap_or_default();

        let mut next_order: Vec<String> = Vec::with_capacity(valid_set.len());
        let mut seen: HashSet<String> = HashSet::new();

        for item in existing {
            let normalized = match WorkspaceTabRef::parse_order_key(&item) {
                WorkspaceTabRef::Chat(id) => chat_tab_order_key(&id),
                WorkspaceTabRef::Terminal(id) => terminal_tab_order_key(&id),
            };

            if valid_set.contains(normalized.as_str()) && seen.insert(normalized.clone()) {
                next_order.push(normalized);
            }
        }

        for key in valid_chat_keys.into_iter().chain(valid_term_keys) {
            if seen.insert(key.clone()) {
                next_order.push(key);
            }
        }

        if next_order.is_empty() {
            self.workspace_tab_order.remove(workspace_id);
        } else {
            self.workspace_tab_order
                .insert(workspace_id.clone(), next_order);
        }
    }

    fn select_replacement_tab_after_close(&mut self, preferred_workspace: Option<&WorkspaceId>) {
        let replacement = preferred_workspace
            .and_then(|ws_id| {
                self.workspace_tabs(ws_id)
                    .into_iter()
                    .next()
                    .map(|t| (ws_id.clone(), t))
            })
            .or_else(|| {
                self.workspaces.iter().find_map(|ws| {
                    self.workspace_tabs(&ws.id)
                        .into_iter()
                        .next()
                        .map(|t| (ws.id.clone(), t))
                })
            });

        match replacement {
            Some((ws_id, WorkspaceTabRef::Chat(chat_id))) => {
                self.active_workspace_id = Some(ws_id);
                self.active_chat_id = Some(chat_id.clone());
                self.active_terminal_id = None;
                self.last_evicted_chat_id = self.background_views.touch(chat_id);

                self.clear_foreground_chat_unread();
            }
            Some((ws_id, WorkspaceTabRef::Terminal(term_id))) => {
                self.active_workspace_id = Some(ws_id);
                self.active_chat_id = None;
                self.active_terminal_id = Some(term_id);
            }
            None => {
                self.active_chat_id = None;
                self.active_terminal_id = None;
            }
        }
    }

    /// Reorders any mixed Chat or Terminal tab within `workspace_id`.
    pub fn reorder_workspace_tab(
        &mut self,
        workspace_id: &WorkspaceId,
        source: &WorkspaceTabRef,
        target: &WorkspaceTabRef,
        cx: &mut Context<Self>,
    ) {
        if source == target {
            return;
        }

        self.sync_workspace_tab_order_for(workspace_id);

        let src_key = source.order_key();
        let dst_key = target.order_key();

        let Some(entries) = self.workspace_tab_order.get_mut(workspace_id) else {
            return;
        };

        let Some(src_idx) = entries.iter().position(|entry| entry == &src_key) else {
            return;
        };

        let Some(dst_idx) = entries.iter().position(|entry| entry == &dst_key) else {
            return;
        };

        let moved = entries.remove(src_idx);

        entries.insert(dst_idx, moved);

        // Keep `self.chats` relative order aligned with the mixed tab order for this workspace.
        let ordered_chats: Vec<ChatId> = entries
            .iter()
            .filter_map(|raw| match WorkspaceTabRef::parse_order_key(raw) {
                WorkspaceTabRef::Chat(id) => Some(id),
                WorkspaceTabRef::Terminal(_) => None,
            })
            .collect();

        let slot_indices: Vec<usize> = self
            .chats
            .iter()
            .enumerate()
            .filter_map(|(idx, chat)| (&chat.workspace_id == workspace_id).then_some(idx))
            .collect();

        if slot_indices.len() == ordered_chats.len() {
            let mut reordered: Vec<ChatSummary> = Vec::with_capacity(slot_indices.len());

            for id in &ordered_chats {
                if let Some(chat) = self.chats.iter().find(|c| &c.chat_id == id) {
                    reordered.push(chat.clone());
                }
            }

            if reordered.len() == slot_indices.len() {
                for (slot_idx, chat) in slot_indices.into_iter().zip(reordered) {
                    self.chats[slot_idx] = chat;
                }
            }
        }

        self.persist_desktop_ui(DesktopUiStatePatch {
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_detected_terminal_profiles(
        &mut self,
        profiles: Vec<TerminalProfile>,
        cx: &mut Context<Self>,
    ) {
        if self.detected_terminal_profiles == profiles {
            return;
        }

        self.detected_terminal_profiles = profiles;

        self.notify_if_visible(cx);
    }

    pub fn create_terminal_tab(
        &mut self,
        workspace_id: Option<WorkspaceId>,
        profile_id: Option<TerminalProfileId>,
        cwd_override: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<TerminalSummary> {
        let workspace = workspace_id
            .as_ref()
            .and_then(|id| self.workspaces.iter().find(|ws| &ws.id == id))
            .or_else(|| self.active_workspace())
            .or_else(|| self.workspaces.first())
            .cloned()
            .context("add a workspace before opening a terminal")?;

        let merged = self.merged_terminal_profiles();

        let profile = profile_id
            .as_ref()
            .and_then(|id| merged.iter().find(|p| &p.id == id))
            .or_else(|| {
                resolve_effective_default_profile(
                    &merged,
                    self.preferences.terminal.default_profile_id.as_ref(),
                )
            })
            .cloned();

        let shell = profile
            .as_ref()
            .map(|p| p.command.clone())
            .filter(|cmd| !cmd.trim().is_empty())
            .unwrap_or_else(resolve_default_shell);

        let cwd = cwd_override
            .filter(|c| !c.trim().is_empty())
            .or_else(|| {
                profile
                    .as_ref()
                    .and_then(|p| resolve_profile_cwd(p, Some(&workspace.root_path)))
                    .map(|path| path.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| workspace.root_path.clone());

        let now = now_ms();

        let record = TerminalRecord {
            id: TerminalId::from(format!("term-{}", Uuid::new_v4())),
            workspace_id: workspace.id.clone(),
            placement: TerminalPlacement::WorkspaceTab,
            profile_id: profile.as_ref().map(|p| p.id.clone()),
            cwd,
            shell,
            title: String::new(),
            custom_title: None,
            hibernated: false,
            created_at_ms: now,
            updated_at_ms: now,
        };

        self.bridge.upsert_terminal(&record)?;

        let summary = TerminalSummary::from(record);

        self.terminals.insert(0, summary.clone());
        self.collapsed_workspaces.remove(&workspace.id);
        self.prepend_workspace_tab_key(&workspace.id, terminal_tab_order_key(&summary.id));

        self.active_workspace_id = Some(workspace.id.clone());
        self.active_chat_id = None;
        self.active_terminal_id = Some(summary.id.clone());
        self.active_surface = ActiveSurface::Workspace;

        self.nav_history.push(self.current_nav_target());

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(Some(workspace.id)),
            active_chat_id: Some(None),
            active_terminal_id: Some(Some(summary.id.clone())),
            collapsed_workspace_ids: Some(self.collapsed_workspaces.iter().cloned().collect()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);

        Ok(summary)
    }

    pub fn select_terminal(&mut self, terminal_id: &TerminalId, cx: &mut Context<Self>) {
        let Some(workspace_id) = self
            .terminals
            .iter()
            .find(|term| &term.id == terminal_id && term.is_workspace_tab())
            .map(|term| term.workspace_id.clone())
        else {
            return;
        };

        let same_target = self.active_surface == ActiveSurface::Workspace
            && self.active_terminal_id.as_ref() == Some(terminal_id)
            && self.active_chat_id.is_none();

        if same_target {
            return;
        }

        self.active_workspace_id = Some(workspace_id.clone());
        self.active_chat_id = None;
        self.active_terminal_id = Some(terminal_id.clone());
        self.active_surface = ActiveSurface::Workspace;

        self.nav_history.push(self.current_nav_target());

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(Some(workspace_id)),
            active_chat_id: Some(None),
            active_terminal_id: Some(Some(terminal_id.clone())),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn rename_terminal(
        &mut self,
        terminal_id: &TerminalId,
        raw_title: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let normalized = normalize_terminal_custom_title(raw_title);

        self.bridge
            .rename_terminal(terminal_id, normalized.as_deref())?;

        if let Some(term) = self.terminals.iter_mut().find(|t| &t.id == terminal_id) {
            term.custom_title = normalized;
            term.updated_at_ms = now_ms();
        }

        self.notify_if_visible(cx);

        Ok(())
    }

    pub fn hibernate_terminal(&mut self, terminal_id: &TerminalId, cx: &mut Context<Self>) {
        if self.hibernate_terminal_inner(terminal_id) {
            self.notify_if_visible(cx);
        }
    }

    fn hibernate_terminal_inner(&mut self, terminal_id: &TerminalId) -> bool {
        if let Some(registry) = self.bridge.terminal_registry() {
            registry.remove_and_shutdown(terminal_id);
        }

        let _ = self.bridge.set_terminal_hibernated(terminal_id, true);

        if let Some(term) = self.terminals.iter_mut().find(|t| &t.id == terminal_id) {
            term.hibernated = true;
            term.busy = false;
            term.state = TerminalRuntimeState::Hibernated;
            term.updated_at_ms = now_ms();

            return true;
        }

        false
    }

    fn hibernate_chat_drawer_inner(&mut self, chat_id: &ChatId) -> bool {
        let Some(drawer_id) = self
            .terminals
            .iter()
            .find(|term| term.drawer_chat_id() == Some(chat_id) && !term.hibernated)
            .map(|term| term.id.clone())
        else {
            return false;
        };

        self.hibernate_terminal_inner(&drawer_id)
    }

    fn resume_chat_drawer_inner(&mut self, chat_id: &ChatId) {
        let Some(drawer_id) = self
            .terminals
            .iter()
            .find(|term| term.drawer_chat_id() == Some(chat_id) && term.hibernated)
            .map(|term| term.id.clone())
        else {
            return;
        };

        let _ = self.bridge.set_terminal_hibernated(&drawer_id, false);

        if let Some(term) = self.terminals.iter_mut().find(|t| t.id == drawer_id) {
            term.hibernated = false;
            term.state = TerminalRuntimeState::Dormant;
            term.updated_at_ms = now_ms();
        }
    }

    pub fn resume_terminal(&mut self, terminal_id: &TerminalId, cx: &mut Context<Self>) {
        let Some(workspace_id) = self
            .terminals
            .iter()
            .find(|term| &term.id == terminal_id && term.is_workspace_tab())
            .map(|term| term.workspace_id.clone())
        else {
            return;
        };

        let _ = self.bridge.set_terminal_hibernated(terminal_id, false);

        if let Some(term) = self.terminals.iter_mut().find(|t| &t.id == terminal_id) {
            term.hibernated = false;
            term.state = TerminalRuntimeState::Dormant;
            term.busy = false;
            term.updated_at_ms = now_ms();
        }

        self.active_workspace_id = Some(workspace_id.clone());
        self.active_chat_id = None;
        self.active_terminal_id = Some(terminal_id.clone());
        self.active_surface = ActiveSurface::Workspace;

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(Some(workspace_id)),
            active_chat_id: Some(None),
            active_terminal_id: Some(Some(terminal_id.clone())),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn close_terminal_tab(
        &mut self,
        terminal_id: &TerminalId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        self.remove_terminal_from_shell(terminal_id)?;

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(self.active_workspace_id.clone()),
            active_chat_id: Some(self.active_chat_id.clone()),
            active_terminal_id: Some(self.active_terminal_id.clone()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);

        Ok(())
    }

    fn remove_terminal_from_shell(&mut self, terminal_id: &TerminalId) -> Result<()> {
        if let Some(registry) = self.bridge.terminal_registry() {
            registry.remove_and_shutdown(terminal_id);
        }

        self.bridge.delete_terminal(terminal_id)?;

        let workspace_id = self
            .terminals
            .iter()
            .find(|term| &term.id == terminal_id)
            .map(|term| term.workspace_id.clone());

        self.terminals.retain(|term| &term.id != terminal_id);
        self.nav_history.remove_terminal(terminal_id);

        if let Some(ws_id) = &workspace_id {
            self.sync_workspace_tab_order_for(ws_id);
        }

        if self.active_terminal_id.as_ref() == Some(terminal_id) {
            self.select_replacement_tab_after_close(workspace_id.as_ref());
        }

        Ok(())
    }

    /// Toggles the bottom terminal drawer for `chat_id`, creating it on first open.
    pub fn toggle_chat_drawer(
        &mut self,
        chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) -> Result<Option<TerminalSummary>> {
        if let Some(existing) = self
            .terminals
            .iter()
            .find(|term| term.drawer_chat_id() == Some(chat_id))
            .cloned()
        {
            let next_open = !existing.is_drawer_open();

            self.bridge
                .set_terminal_drawer_open(&existing.id, next_open)?;

            if let Some(slot) = self.terminals.iter_mut().find(|t| t.id == existing.id) {
                slot.placement = TerminalPlacement::ChatDrawer {
                    chat_id: chat_id.clone(),
                    open: next_open,
                };

                if next_open && slot.hibernated {
                    let _ = self.bridge.set_terminal_hibernated(&slot.id, false);

                    slot.hibernated = false;
                    slot.state = TerminalRuntimeState::Dormant;
                }

                slot.updated_at_ms = now_ms();

                let updated = slot.clone();

                self.notify_if_visible(cx);

                return Ok(Some(updated));
            }
        }

        let created = self.open_or_create_chat_drawer(chat_id, cx)?;

        Ok(Some(created))
    }

    /// Ensures `chat_id` has an open, non-hibernated bottom terminal drawer.
    pub fn open_or_create_chat_drawer(
        &mut self,
        chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) -> Result<TerminalSummary> {
        if let Some(existing) = self
            .terminals
            .iter()
            .find(|term| term.drawer_chat_id() == Some(chat_id))
            .cloned()
        {
            if !existing.is_drawer_open() || existing.hibernated {
                self.bridge.set_terminal_drawer_open(&existing.id, true)?;

                if existing.hibernated {
                    let _ = self.bridge.set_terminal_hibernated(&existing.id, false);
                }

                if let Some(slot) = self.terminals.iter_mut().find(|t| t.id == existing.id) {
                    slot.placement = TerminalPlacement::ChatDrawer {
                        chat_id: chat_id.clone(),
                        open: true,
                    };

                    if slot.hibernated {
                        slot.hibernated = false;
                        slot.state = TerminalRuntimeState::Dormant;
                    }

                    slot.updated_at_ms = now_ms();

                    let updated = slot.clone();

                    self.notify_if_visible(cx);

                    return Ok(updated);
                }
            }

            return Ok(existing);
        }

        let chat = self
            .chats
            .iter()
            .find(|chat| &chat.chat_id == chat_id)
            .cloned()
            .context("conversation not found")?;

        let merged = self.merged_terminal_profiles();

        let profile = resolve_effective_default_profile(
            &merged,
            self.preferences.terminal.default_profile_id.as_ref(),
        )
        .cloned();

        let shell = profile
            .as_ref()
            .map(|p| p.command.clone())
            .filter(|cmd| !cmd.trim().is_empty())
            .unwrap_or_else(resolve_default_shell);

        let cwd = if !chat.cwd.trim().is_empty() {
            chat.cwd
        } else {
            self.workspaces
                .iter()
                .find(|ws| ws.id == chat.workspace_id)
                .map(|ws| ws.root_path.clone())
                .unwrap_or_default()
        };

        let now = now_ms();

        let record = TerminalRecord {
            id: TerminalId::from(format!("term-{}", Uuid::new_v4())),
            workspace_id: chat.workspace_id,
            placement: TerminalPlacement::ChatDrawer {
                chat_id: chat.chat_id,
                open: true,
            },
            profile_id: profile.as_ref().map(|p| p.id.clone()),
            cwd,
            shell,
            title: String::new(),
            custom_title: None,
            hibernated: false,
            created_at_ms: now,
            updated_at_ms: now,
        };

        self.bridge.upsert_terminal(&record)?;

        let summary = TerminalSummary::from(record);

        self.terminals.push(summary.clone());
        self.notify_if_visible(cx);

        Ok(summary)
    }

    /// Folds the chat drawer without terminating its running PTY.
    pub fn minimize_chat_drawer(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let Some(drawer_id) = self
            .terminals
            .iter()
            .find(|term| term.drawer_chat_id() == Some(chat_id) && term.is_drawer_open())
            .map(|term| term.id.clone())
        else {
            return;
        };

        let _ = self.bridge.set_terminal_drawer_open(&drawer_id, false);

        if let Some(slot) = self.terminals.iter_mut().find(|t| t.id == drawer_id) {
            slot.placement = TerminalPlacement::ChatDrawer {
                chat_id: chat_id.clone(),
                open: false,
            };

            slot.updated_at_ms = now_ms();
        }

        self.notify_if_visible(cx);
    }

    /// Closes and destroys the chat drawer PTY directly (no confirmation prompt).
    pub fn close_chat_drawer(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> Result<()> {
        let Some(drawer_id) = self
            .terminals
            .iter()
            .find(|term| term.drawer_chat_id() == Some(chat_id))
            .map(|term| term.id.clone())
        else {
            return Ok(());
        };

        if let Some(registry) = self.bridge.terminal_registry() {
            registry.remove_and_shutdown(&drawer_id);
        }

        self.bridge.delete_terminal(&drawer_id)?;
        self.terminals.retain(|term| term.id != drawer_id);
        self.notify_if_visible(cx);

        Ok(())
    }

    /// Promotes a chat bottom drawer to a standalone workspace terminal tab in place
    /// with zero PTY restart and zero lost scrollback/blocks.
    pub fn promote_terminal_drawer_to_tab(
        &mut self,
        terminal_id: &TerminalId,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        let now = now_ms();

        let Some(pos) = self
            .terminals
            .iter()
            .position(|term| &term.id == terminal_id && !term.is_workspace_tab())
        else {
            return Ok(false);
        };

        self.bridge.promote_drawer_to_tab(terminal_id, now)?;

        let workspace_id = self.terminals[pos].workspace_id.clone();

        self.terminals[pos].placement = TerminalPlacement::WorkspaceTab;
        self.terminals[pos].created_at_ms = now;
        self.terminals[pos].updated_at_ms = now;

        self.collapsed_workspaces.remove(&workspace_id);
        self.prepend_workspace_tab_key(&workspace_id, terminal_tab_order_key(terminal_id));

        self.active_workspace_id = Some(workspace_id.clone());
        self.active_chat_id = None;
        self.active_terminal_id = Some(terminal_id.clone());
        self.active_surface = ActiveSurface::Workspace;

        self.nav_history.push(self.current_nav_target());

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(Some(workspace_id)),
            active_chat_id: Some(None),
            active_terminal_id: Some(Some(terminal_id.clone())),
            collapsed_workspace_ids: Some(self.collapsed_workspaces.iter().cloned().collect()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);

        Ok(true)
    }

    pub fn set_terminal_drawer_height(&mut self, height_px: u32, cx: &mut Context<Self>) {
        let clamped = clamp_terminal_drawer_height(height_px);

        if self.terminal_drawer_height == clamped {
            return;
        }

        self.terminal_drawer_height = clamped;

        self.persist_desktop_ui(DesktopUiStatePatch {
            terminal_drawer_height: Some(clamped),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);
    }

    /// Updates runtime lifecycle fields for one terminal, skipping notifications on no-op updates.
    pub fn set_terminal_runtime_state(
        &mut self,
        terminal_id: &TerminalId,
        state: TerminalRuntimeState,
        uses_conpty: Option<bool>,
        grid: Option<(u16, u16)>,
        cx: &mut Context<Self>,
    ) {
        let Some(term) = self.terminals.iter_mut().find(|t| &t.id == terminal_id) else {
            return;
        };

        let mut changed = false;

        if term.state != state {
            term.state = state;

            if matches!(
                state,
                TerminalRuntimeState::Exited(_)
                    | TerminalRuntimeState::Hibernated
                    | TerminalRuntimeState::Dormant
            ) {
                term.busy = false;
            }

            changed = true;
        }

        if let Some(conpty) = uses_conpty
            && term.uses_conpty != conpty
        {
            term.uses_conpty = conpty;
            changed = true;
        }

        if let Some((cols, rows)) = grid
            && (term.cols != cols || term.rows != rows)
        {
            term.cols = cols;
            term.rows = rows;
            changed = true;
        }

        if changed {
            self.notify_if_visible(cx);
        }
    }

    pub fn set_terminal_busy(
        &mut self,
        terminal_id: &TerminalId,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(term) = self.terminals.iter_mut().find(|t| &t.id == terminal_id) else {
            return false;
        };

        let was_busy = term.busy;

        if was_busy == busy {
            return false;
        }

        term.busy = busy;

        self.notify_if_visible(cx);

        was_busy && !busy
    }

    pub fn update_terminal_osc_meta(
        &mut self,
        terminal_id: &TerminalId,
        title: Option<String>,
        cwd: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(term) = self.terminals.iter_mut().find(|t| &t.id == terminal_id) else {
            return;
        };

        let mut changed = false;

        if let Some(next_title) = title
            && term.title != next_title
        {
            term.title = next_title;
            changed = true;
        }

        if let Some(next_cwd) = cwd
            && !next_cwd.trim().is_empty()
            && term.cwd != next_cwd
        {
            term.cwd = next_cwd;
            changed = true;
        }

        if !changed {
            return;
        }

        term.updated_at_ms = now_ms();

        let _ = self
            .bridge
            .update_terminal_meta(&term.id, &term.title, &term.cwd, &term.shell);

        self.notify_if_visible(cx);
    }

    pub fn patch_terminal_preferences(
        &mut self,
        patch: TerminalPreferencesPatch,
        cx: &mut Context<Self>,
    ) {
        let mut next = self.preferences.terminal.clone();

        next.apply_patch(patch.clone());

        if next == self.preferences.terminal {
            return;
        }

        self.preferences.terminal = next;
        self.terminal_prefs_revision = self.terminal_prefs_revision.wrapping_add(1);

        self.persist_preferences(AppPreferencesPatch {
            terminal: Some(patch),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);
    }

    /// Cycles through mixed Chat + Terminal tabs in the active workspace (`delta = -1 | 1`).
    pub fn cycle_workspace_tab(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(ws_id) = self.active_workspace_id.clone() else {
            return;
        };

        let tabs = self.workspace_tabs(&ws_id);

        if tabs.len() < 2 {
            return;
        }

        let current = self
            .active_terminal_id
            .as_ref()
            .map(|id| WorkspaceTabRef::Terminal(id.clone()))
            .or_else(|| {
                self.active_chat_id
                    .as_ref()
                    .map(|id| WorkspaceTabRef::Chat(id.clone()))
            });

        let cur_idx = current
            .as_ref()
            .and_then(|cur| tabs.iter().position(|tab| tab == cur))
            .unwrap_or(0);

        let len = tabs.len() as isize;
        let next_idx = ((cur_idx as isize + delta).rem_euclid(len)) as usize;

        match &tabs[next_idx] {
            WorkspaceTabRef::Chat(chat_id) => self.select_chat(chat_id, cx),
            WorkspaceTabRef::Terminal(term_id) => self.select_terminal(term_id, cx),
        }
    }

    /// Selects the 1-based tab in the active workspace (`9` jumps to the last tab).
    pub fn select_workspace_tab_index(&mut self, index_1_based: usize, cx: &mut Context<Self>) {
        let Some(ws_id) = self.active_workspace_id.clone() else {
            return;
        };

        let tabs = self.workspace_tabs(&ws_id);

        if tabs.is_empty() || index_1_based == 0 {
            return;
        }

        let target_idx = if index_1_based >= 9 {
            tabs.len() - 1
        } else {
            match index_1_based - 1 {
                idx if idx < tabs.len() => idx,
                _ => return,
            }
        };

        match &tabs[target_idx] {
            WorkspaceTabRef::Chat(chat_id) => self.select_chat(chat_id, cx),
            WorkspaceTabRef::Terminal(term_id) => self.select_terminal(term_id, cx),
        }
    }

    /// Resolves the destination conversation for Terminal -> Agent ("Ask Agent"):
    /// 1. Bound chat (when triggered from a `ChatDrawer`)
    /// 2. Currently active non-hibernated chat
    /// 3. Most recently updated non-hibernated chat in the terminal's workspace
    /// 4. Most recently updated non-hibernated chat globally
    pub fn find_ask_agent_target_chat(&self, source_terminal_id: &TerminalId) -> Option<ChatId> {
        let source = self.terminal_by_id(source_terminal_id)?;

        if let Some(bound_chat_id) = source.drawer_chat_id()
            && self
                .chats
                .iter()
                .any(|chat| &chat.chat_id == bound_chat_id && !chat.hibernated)
        {
            return Some(bound_chat_id.clone());
        }

        if let Some(active) = self.active_chat()
            && !active.hibernated
        {
            return Some(active.chat_id.clone());
        }

        if let Some(ws_chat) = self
            .chats
            .iter()
            .filter(|chat| chat.workspace_id == source.workspace_id && !chat.hibernated)
            .max_by_key(|chat| chat.updated_at_ms)
        {
            return Some(ws_chat.chat_id.clone());
        }

        self.chats
            .iter()
            .filter(|chat| !chat.hibernated)
            .max_by_key(|chat| chat.updated_at_ms)
            .map(|chat| chat.chat_id.clone())
    }

    /// Updates a chat's activity status with diff guarding so redundant updates skip notifications.
    pub fn update_chat_phase(
        &mut self,
        chat_id: &ChatId,
        phase: ChatPhase,
        cx: &mut Context<Self>,
    ) {
        self.update_chat_phase_with_approval_subagent(chat_id, phase, None, cx);
    }

    pub fn update_chat_phase_with_approval_subagent(
        &mut self,
        chat_id: &ChatId,
        phase: ChatPhase,
        approval_subagent_label: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id) else {
            return;
        };

        if chat.phase == phase {
            return;
        }

        let prev_phase = chat.phase;
        let raw_title = chat.title.clone();
        let latest_preview = chat.activity.latest_preview.clone();
        let pending_blocker_title = chat.activity.pending_blocker_title.clone();

        chat.phase = phase;

        let is_foreground_chat = self.window_visible
            && self.window_active
            && self.active_surface == ActiveSurface::Workspace
            && self.active_terminal_id.is_none()
            && self.active_chat_id.as_ref() == Some(chat_id);

        if !is_foreground_chat
            && matches!(
                prev_phase,
                ChatPhase::Prompting | ChatPhase::AwaitingPermission
            )
            && phase == ChatPhase::Ready
        {
            chat.activity.has_unread = true;
        }

        if let Some(kind) = evaluate_phase_notification(PhaseNotificationInput {
            prev_phase,
            next_phase: phase,
            is_foreground_chat,
            notify_on_turn_complete: self.preferences.notify_on_turn_complete,
            notify_on_approval: self.preferences.notify_on_approval,
        }) {
            let chat_title = display_chat_title(&raw_title, cx);
            let show_output = self.preferences.notify_show_output_preview;

            let (title, body) = match kind {
                DesktopNotificationKind::TurnComplete => {
                    let preview = show_output
                        .then_some(latest_preview.as_deref())
                        .flatten()
                        .map(str::trim)
                        .filter(|text| !text.is_empty());

                    if let Some(preview) = preview {
                        (
                            format!(
                                "{chat_title} · {}",
                                tr!(cx, "settings.notify_turn_complete_title")
                            ),
                            preview.to_string(),
                        )
                    } else {
                        (
                            tr!(cx, "settings.notify_turn_complete_title").to_string(),
                            tr!(cx, "settings.notify_turn_complete_body", chat = chat_title)
                                .to_string(),
                        )
                    }
                }
                DesktopNotificationKind::ApprovalNeeded => {
                    let detail = show_output
                        .then_some(pending_blocker_title.as_deref())
                        .flatten()
                        .map(str::trim)
                        .filter(|text| !text.is_empty());

                    let (title, base_body) = if let Some(detail) = detail {
                        (
                            format!(
                                "{chat_title} · {}",
                                tr!(cx, "settings.notify_approval_title")
                            ),
                            detail.to_string(),
                        )
                    } else {
                        (
                            tr!(cx, "settings.notify_approval_title").to_string(),
                            tr!(cx, "settings.notify_approval_body", chat = chat_title).to_string(),
                        )
                    };

                    let body = approval_subagent_label
                        .map(str::trim)
                        .filter(|label| !label.is_empty())
                        .map_or(base_body.clone(), |label| format!("[{label}] {base_body}"));

                    (title, body)
                }
            };

            self.dispatch_desktop_notification(
                DesktopNotification {
                    kind,
                    chat_id: Some(chat_id.clone()),
                    title,
                    body,
                },
                cx,
            );
        }

        self.notify_if_visible(cx);
    }

    /// Updates a chat's aggregated live activity (subagents, background tasks, plan progress,
    /// pending blockers, latest preview) while preserving unread state.
    pub fn sync_chat_activity(
        &mut self,
        chat_id: &ChatId,
        mut activity: ChatActivitySummary,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = self.chats.iter_mut().find(|c| &c.chat_id == chat_id) else {
            return;
        };

        // Preserve unread flag until cleared via `mark_chat_read` or `select_chat`.
        activity.has_unread = chat.activity.has_unread || activity.has_unread;

        if chat.activity == activity {
            return;
        }

        chat.activity = activity;

        self.notify_if_visible(cx);
    }

    /// Clears the unread indicator on `chat_id`.
    pub fn mark_chat_read(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        #[cfg(not(test))]
        dismiss_os_notification(chat_id);

        let Some(chat) = self.chats.iter_mut().find(|c| &c.chat_id == chat_id) else {
            return;
        };

        if !chat.activity.has_unread {
            return;
        }

        chat.activity.has_unread = false;

        self.notify_if_visible(cx);
    }

    fn dispatch_desktop_notification(
        &self,
        notification: DesktopNotification,
        cx: &mut Context<Self>,
    ) {
        if let Some(sink) = self.notification_sink.clone() {
            sink(notification);

            return;
        }

        #[cfg(not(test))]
        {
            let _ = cx;

            submit_os_notification(notification);
        }

        #[cfg(test)]
        let _ = (notification, cx);
    }

    pub fn sync_chat_title(&mut self, chat_id: &ChatId, title: String, cx: &mut Context<Self>) {
        let trimmed = title.trim();

        let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id) else {
            return;
        };

        if chat.title == trimmed {
            return;
        }

        chat.title = trimmed.to_string();

        self.notify_if_visible(cx);
    }

    /// Advances a chat's last-activity timestamp monotonically when newer user prompts or agent
    /// replies arrive so sidebar tabs, feed cards, and quick search reflect live recency.
    pub fn sync_chat_updated_at(
        &mut self,
        chat_id: &ChatId,
        updated_at_ms: u64,
        cx: &mut Context<Self>,
    ) {
        if updated_at_ms == 0 {
            return;
        }

        let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id) else {
            return;
        };

        if updated_at_ms <= chat.updated_at_ms {
            return;
        }

        chat.updated_at_ms = updated_at_ms;

        self.notify_if_visible(cx);
    }

    pub fn switch_chat_provider(
        &mut self,
        chat_id: &ChatId,
        provider_id: &ProviderId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let Some(provider) = self.provider_by_id(provider_id).cloned() else {
            bail!("provider not found");
        };

        self.bridge.update_chat_provider(chat_id, &provider)?;

        let provider_kind = provider.kind();

        if let Some(chat) = self.chats.iter_mut().find(|chat| &chat.chat_id == chat_id) {
            chat.provider_id = provider.id;
            chat.provider_kind = provider_kind;
            chat.last_mode_id = None;
            chat.last_model_id = None;
            chat.last_thought_level = None;
            chat.updated_at_ms = now_ms();
        }

        self.notify_if_visible(cx);

        Ok(())
    }

    pub fn go_back(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(target) = self.nav_history.go_back() else {
            return false;
        };

        self.apply_nav_target(target, cx);

        true
    }

    pub fn go_forward(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(target) = self.nav_history.go_forward() else {
            return false;
        };

        self.apply_nav_target(target, cx);

        true
    }

    pub fn toggle_quick_appearance(&mut self, cx: &mut Context<Self>) {
        let next = match self.resolved_appearance() {
            ThemeAppearance::Light => ThemePreference::Dark,
            ThemeAppearance::Dark => ThemePreference::Light,
        };

        self.set_theme_preference(next, cx);
    }

    pub fn set_theme_preference(&mut self, preference: ThemePreference, cx: &mut Context<Self>) {
        if self.preferences.theme == preference {
            return;
        }

        self.preferences.theme = preference;

        self.persist_preferences(AppPreferencesPatch {
            theme: Some(preference),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_if_visible(cx);
    }

    pub fn set_theme_id(&mut self, theme_id: &'static str, cx: &mut Context<Self>) {
        let id = ThemeId::from(theme_id);

        self.preferences.light_theme_id = id.clone();
        self.preferences.dark_theme_id = id.clone();

        self.persist_preferences(AppPreferencesPatch {
            light_theme_id: Some(id.clone()),
            dark_theme_id: Some(id),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_if_visible(cx);
    }

    pub fn set_contrast(&mut self, contrast: ThemeContrast, cx: &mut Context<Self>) {
        if self.contrast == contrast {
            return;
        }

        let pref = contrast_to_preference(contrast);

        self.contrast = contrast;
        self.preferences.theme_contrast = pref;

        self.persist_preferences(AppPreferencesPatch {
            theme_contrast: Some(pref),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_if_visible(cx);
    }

    pub fn set_accent_color(&mut self, accent: Option<&str>, cx: &mut Context<Self>) {
        let next = accent.map(str::to_string);

        if self.preferences.accent_color == next {
            return;
        }

        self.preferences.accent_color = next.clone();

        self.persist_preferences(AppPreferencesPatch {
            accent_color: Some(next),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_if_visible(cx);
    }

    pub fn set_diff_palette(&mut self, palette: DiffPalettePreference, cx: &mut Context<Self>) {
        if self.preferences.diff_palette == palette {
            return;
        }

        self.preferences.diff_palette = palette;

        self.persist_preferences(AppPreferencesPatch {
            diff_palette: Some(palette),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_if_visible(cx);
    }

    pub fn set_locale_preference(&mut self, locale: LocalePreference, cx: &mut Context<Self>) {
        if self.preferences.locale == locale {
            return;
        }

        self.preferences.locale = locale;

        self.persist_preferences(AppPreferencesPatch {
            locale: Some(locale),
            ..AppPreferencesPatch::default()
        });

        self.apply_locale(cx);
        self.notify_if_visible(cx);
    }

    pub fn toggle_locale(&mut self, cx: &mut Context<Self>) {
        let next = match self.resolved_locale() {
            ResolvedLocale::En => LocalePreference::ZhCn,
            ResolvedLocale::ZhCn => LocalePreference::En,
        };

        self.set_locale_preference(next, cx);
    }

    pub fn set_send_shortcut(&mut self, shortcut: SendShortcut, cx: &mut Context<Self>) {
        if self.preferences.send_shortcut == shortcut {
            return;
        }

        self.preferences.send_shortcut = shortcut;

        self.persist_preferences(AppPreferencesPatch {
            send_shortcut: Some(shortcut),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_busy_submit_behavior(
        &mut self,
        behavior: BusySubmitBehavior,
        cx: &mut Context<Self>,
    ) {
        if self.preferences.busy_submit_behavior == behavior {
            return;
        }

        self.preferences.busy_submit_behavior = behavior;

        self.persist_preferences(AppPreferencesPatch {
            busy_submit_behavior: Some(behavior),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_codex_merge_skills_in_slash(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.preferences.codex_merge_skills_in_slash == enabled {
            return;
        }

        self.preferences.codex_merge_skills_in_slash = enabled;

        self.persist_preferences(AppPreferencesPatch {
            codex_merge_skills_in_slash: Some(enabled),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_notify_on_turn_complete(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.preferences.notify_on_turn_complete == enabled {
            return;
        }

        self.preferences.notify_on_turn_complete = enabled;

        self.persist_preferences(AppPreferencesPatch {
            notify_on_turn_complete: Some(enabled),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_notify_on_approval(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.preferences.notify_on_approval == enabled {
            return;
        }

        self.preferences.notify_on_approval = enabled;

        self.persist_preferences(AppPreferencesPatch {
            notify_on_approval: Some(enabled),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_notify_show_output_preview(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.preferences.notify_show_output_preview == enabled {
            return;
        }

        self.preferences.notify_show_output_preview = enabled;

        self.persist_preferences(AppPreferencesPatch {
            notify_show_output_preview: Some(enabled),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_notify_mobile_push(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.preferences.notify_mobile_push == enabled {
            return;
        }

        self.preferences.notify_mobile_push = enabled;

        self.persist_preferences(AppPreferencesPatch {
            notify_mobile_push: Some(enabled),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_auto_pre_trust_workspaces(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.preferences.auto_pre_trust_workspaces == enabled {
            return;
        }

        self.preferences.auto_pre_trust_workspaces = enabled;

        self.persist_preferences(AppPreferencesPatch {
            auto_pre_trust_workspaces: Some(enabled),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_monitor_external_session_changes(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.preferences.monitor_external_session_changes == enabled {
            return;
        }

        self.preferences.monitor_external_session_changes = enabled;

        if !enabled {
            self.external_sync_statuses.clear();

            for chat in &mut self.chats {
                chat.has_external_update = false;
            }
        }

        self.persist_preferences(AppPreferencesPatch {
            monitor_external_session_changes: Some(enabled),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_reduce_motion(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.preferences.reduce_motion == enabled {
            return;
        }

        self.preferences.reduce_motion = enabled;

        cx.set_reduce_motion(enabled);

        self.persist_preferences(AppPreferencesPatch {
            reduce_motion: Some(enabled),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_if_visible(cx);
    }

    pub fn set_light_theme_id(&mut self, theme_id: ThemeId, cx: &mut Context<Self>) {
        if self.preferences.light_theme_id == theme_id {
            return;
        }

        self.preferences.light_theme_id = theme_id.clone();

        self.persist_preferences(AppPreferencesPatch {
            light_theme_id: Some(theme_id),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_if_visible(cx);
    }

    pub fn set_dark_theme_id(&mut self, theme_id: ThemeId, cx: &mut Context<Self>) {
        if self.preferences.dark_theme_id == theme_id {
            return;
        }

        self.preferences.dark_theme_id = theme_id.clone();

        self.persist_preferences(AppPreferencesPatch {
            dark_theme_id: Some(theme_id),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_if_visible(cx);
    }

    pub fn set_chat_font_size(&mut self, size: f32, cx: &mut Context<Self>) {
        let clamped = clamp_chat_font_size(f64::from(size));

        if (self.preferences.font_size - clamped).abs() < f32::EPSILON {
            return;
        }

        self.preferences.font_size = clamped;

        self.persist_preferences(AppPreferencesPatch {
            font_size: Some(clamped),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_if_visible(cx);
    }

    pub fn set_transcript_font_size(&mut self, size: f32, cx: &mut Context<Self>) {
        let clamped = clamp_transcript_font_size(f64::from(size));

        if (self.preferences.transcript_font_size - clamped).abs() < f32::EPSILON {
            return;
        }

        self.preferences.transcript_font_size = clamped;

        self.persist_preferences(AppPreferencesPatch {
            transcript_font_size: Some(clamped),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_if_visible(cx);
    }

    pub fn set_ui_font_family(&mut self, family: Option<&str>, cx: &mut Context<Self>) {
        let normalized = normalize_font_family_preference(family);

        if self.preferences.ui_font_family == normalized {
            return;
        }

        self.preferences.ui_font_family = normalized.clone();

        self.persist_preferences(AppPreferencesPatch {
            ui_font_family: Some(normalized),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_if_visible(cx);
    }

    pub fn set_mono_font_family(&mut self, family: Option<&str>, cx: &mut Context<Self>) {
        let normalized = normalize_font_family_preference(family);

        if self.preferences.mono_font_family == normalized {
            return;
        }

        self.preferences.mono_font_family = normalized.clone();

        self.persist_preferences(AppPreferencesPatch {
            mono_font_family: Some(normalized),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_if_visible(cx);
    }

    pub fn set_font_antialiasing(&mut self, mode: FontAntialiasing, cx: &mut Context<Self>) {
        if self.preferences.font_antialiasing == mode {
            return;
        }

        self.preferences.font_antialiasing = mode;

        self.persist_preferences(AppPreferencesPatch {
            font_antialiasing: Some(mode),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        cx.refresh_windows();
        self.notify_if_visible(cx);
    }

    pub fn set_chat_font_family(&mut self, family: Option<&str>, cx: &mut Context<Self>) {
        let normalized = normalize_font_family_preference(family);

        if self.preferences.chat_font_family == normalized {
            return;
        }

        self.preferences.chat_font_family = normalized.clone();

        self.persist_preferences(AppPreferencesPatch {
            chat_font_family: Some(normalized),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_if_visible(cx);
    }

    pub fn set_code_theme(&mut self, code_theme: &str, cx: &mut Context<Self>) {
        let trimmed = code_theme.trim();

        let next = if trimmed.is_empty() {
            "follow-theme".to_string()
        } else {
            trimmed.to_string()
        };

        if self.preferences.code_theme == next {
            return;
        }

        self.preferences.code_theme = next.clone();

        self.persist_preferences(AppPreferencesPatch {
            code_theme: Some(next),
            ..AppPreferencesPatch::default()
        });

        self.apply_theme(cx);
        self.notify_if_visible(cx);
    }

    pub fn refresh_custom_themes(&mut self, cx: &mut Context<Self>) {
        self.custom_themes = self.bridge.list_custom_themes();

        self.apply_theme(cx);
        self.notify_if_visible(cx);
    }

    pub fn import_custom_theme(
        &mut self,
        raw_json: &str,
        cx: &mut Context<Self>,
    ) -> Result<CustomThemeFile> {
        let imported = self.bridge.import_custom_theme(raw_json)?;

        self.custom_themes = imported.themes;

        self.apply_theme(cx);
        self.notify_if_visible(cx);

        Ok(imported.theme)
    }

    pub fn delete_custom_theme(
        &mut self,
        theme_id: &ThemeId,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        let outcome = self.bridge.delete_custom_theme(theme_id)?;

        self.custom_themes = outcome.themes;

        let mut patch = AppPreferencesPatch::default();
        let mut changed_selected = false;

        if &self.preferences.light_theme_id == theme_id {
            let fallback = ThemeId::from(DEFAULT_THEME_ID);

            self.preferences.light_theme_id = fallback.clone();
            patch.light_theme_id = Some(fallback);
            changed_selected = true;
        }

        if &self.preferences.dark_theme_id == theme_id {
            let fallback = ThemeId::from(DEFAULT_THEME_ID);

            self.preferences.dark_theme_id = fallback.clone();
            patch.dark_theme_id = Some(fallback);
            changed_selected = true;
        }

        if changed_selected {
            self.persist_preferences(patch);
        }

        self.apply_theme(cx);
        self.notify_if_visible(cx);

        Ok(outcome.deleted)
    }

    pub fn reset_status_bar_items(&mut self, cx: &mut Context<Self>) {
        self.set_status_bar_items(DEFAULT_STATUS_BAR_ITEMS.to_vec(), cx);
    }

    pub fn update_workspace(
        &mut self,
        mut updated: WorkspaceConfig,
        cx: &mut Context<Self>,
    ) -> Result<WorkspaceConfig> {
        let trimmed_name = updated.name.trim().to_string();

        if trimmed_name.is_empty() {
            bail!("workspace name must not be empty");
        }

        updated.name = trimmed_name;
        updated.updated_at_ms = now_ms();

        let mut deduped_dirs = Vec::new();
        let mut seen = HashSet::new();

        seen.insert(updated.root_path.clone());

        for raw in updated.additional_dirs {
            let trimmed = raw.trim().to_string();

            if !trimmed.is_empty() && seen.insert(trimmed.clone()) {
                deduped_dirs.push(trimmed);
            }
        }

        updated.additional_dirs = deduped_dirs;

        self.bridge.upsert_workspace(&updated)?;

        if let Some(slot) = self.workspaces.iter_mut().find(|ws| ws.id == updated.id) {
            *slot = updated.clone();
        } else {
            self.workspaces.push(updated.clone());
        }

        self.notify_if_visible(cx);

        Ok(updated)
    }

    pub fn refresh_repo_script_trusts(&mut self, cx: &mut Context<Self>) {
        if let Ok(trusts) = self.bridge.list_repo_script_trusts() {
            self.repo_script_trusts = trusts;

            self.notify_if_visible(cx);
        }
    }

    pub fn revoke_workspace_trust(
        &mut self,
        workspace_id: &WorkspaceId,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        let revoked = self.bridge.delete_repo_script_trust(workspace_id)?;

        self.repo_script_trusts
            .retain(|record| &record.workspace_id != workspace_id);

        self.notify_if_visible(cx);

        Ok(revoked)
    }

    pub fn set_keybinding(
        &mut self,
        action_id: &str,
        spec: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let normalized = spec
            .as_deref()
            .map(normalize_shortcut_spec)
            .filter(|value| !value.is_empty());

        self.preferences
            .keybindings
            .insert(action_id.to_string(), normalized);

        self.persist_preferences(AppPreferencesPatch {
            keybindings: Some(self.preferences.keybindings.clone()),
            ..AppPreferencesPatch::default()
        });

        apply_keybindings(&self.preferences.keybindings, cx);

        self.notify_if_visible(cx);
    }

    pub fn reset_keybinding(&mut self, action_id: &str, cx: &mut Context<Self>) {
        if self.preferences.keybindings.remove(action_id).is_none() {
            return;
        }

        self.persist_preferences(AppPreferencesPatch {
            keybindings: Some(self.preferences.keybindings.clone()),
            ..AppPreferencesPatch::default()
        });

        apply_keybindings(&self.preferences.keybindings, cx);

        self.notify_if_visible(cx);
    }

    pub fn reset_all_keybindings(&mut self, cx: &mut Context<Self>) {
        if self.preferences.keybindings.is_empty() {
            return;
        }

        self.preferences.keybindings.clear();

        self.persist_preferences(AppPreferencesPatch {
            keybindings: Some(self.preferences.keybindings.clone()),
            ..AppPreferencesPatch::default()
        });

        apply_keybindings(&self.preferences.keybindings, cx);

        self.notify_if_visible(cx);
    }

    pub fn save_mcp_server(
        &mut self,
        mut server: McpServerConfig,
        cx: &mut Context<Self>,
    ) -> Result<McpServerConfig> {
        let trimmed_name = server.name.trim().to_string();

        if trimmed_name.is_empty() {
            bail!("MCP server name must not be empty");
        }

        server.name = trimmed_name;

        if server.scope == McpServerScope::Global {
            server.workspace_id = None;
        } else if server.workspace_id.is_none() {
            bail!("workspace scope requires selecting a workspace");
        }

        server.transport = match server.transport {
            McpTransportConfig::Stdio { command, args, env } => {
                let trimmed_cmd = command.trim().to_string();

                if trimmed_cmd.is_empty() {
                    bail!("Stdio MCP server requires a command");
                }

                McpTransportConfig::Stdio {
                    command: trimmed_cmd,
                    args: args
                        .into_iter()
                        .map(|arg| arg.trim().to_string())
                        .filter(|arg| !arg.is_empty())
                        .collect(),
                    env: normalize_mcp_key_value_entries(&env),
                }
            }
            McpTransportConfig::Http { url, headers } => McpTransportConfig::Http {
                url: validate_mcp_http_url(&url).map_err(|err| anyhow!(err.user_message()))?,
                headers: normalize_mcp_key_value_entries(&headers),
            },
            McpTransportConfig::Sse { url, headers } => McpTransportConfig::Sse {
                url: validate_mcp_http_url(&url).map_err(|err| anyhow!(err.user_message()))?,
                headers: normalize_mcp_key_value_entries(&headers),
            },
        };

        if server.id.as_str().trim().is_empty() {
            server.id = McpServerId::from(format!("mcp-{}", Uuid::new_v4()));
        }

        server.updated_at_ms = now_ms();

        self.bridge.upsert_mcp_server(&server)?;

        if let Some(slot) = self
            .mcp_servers
            .iter_mut()
            .find(|existing| existing.id == server.id)
        {
            *slot = server.clone();
        } else {
            self.mcp_servers.push(server.clone());
        }

        self.mcp_servers = sort_mcp_servers(&self.mcp_servers);

        self.notify_if_visible(cx);

        Ok(server)
    }

    pub fn toggle_mcp_server_enabled(
        &mut self,
        server_id: &McpServerId,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let Some(mut server) = self
            .mcp_servers
            .iter()
            .find(|entry| &entry.id == server_id)
            .cloned()
        else {
            bail!("MCP server not found");
        };

        if server.enabled == enabled {
            return Ok(());
        }

        server.enabled = enabled;

        self.save_mcp_server(server, cx)?;

        Ok(())
    }

    pub fn delete_mcp_server(
        &mut self,
        server_id: &McpServerId,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        let deleted = self.bridge.delete_mcp_server(server_id)?;

        self.mcp_servers.retain(|entry| &entry.id != server_id);

        self.notify_if_visible(cx);

        Ok(deleted)
    }

    pub fn import_mcp_servers(
        &mut self,
        incoming: ParsedMcpImport,
        strategy: McpImportConflictStrategy,
        cx: &mut Context<Self>,
    ) -> Result<McpImportReport> {
        let report = self.bridge.import_mcp_servers(incoming, strategy)?;

        self.mcp_servers = report.servers.clone();

        self.notify_if_visible(cx);

        Ok(report)
    }

    pub fn set_frame_rate_limit(&mut self, limit: FrameRateLimit, cx: &mut Context<Self>) {
        if self.preferences.frame_rate_limit == limit {
            return;
        }

        self.preferences.frame_rate_limit = limit;

        self.persist_preferences(AppPreferencesPatch {
            frame_rate_limit: Some(limit),
            ..AppPreferencesPatch::default()
        });

        self.sync_stream_coalesce();
        self.notify_if_visible(cx);
    }

    pub fn set_chat_width(&mut self, width: ChatWidthPreference, cx: &mut Context<Self>) {
        if self.preferences.chat_width == width {
            return;
        }

        self.preferences.chat_width = width;

        self.persist_preferences(AppPreferencesPatch {
            chat_width: Some(width),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_status_bar_items(
        &mut self,
        items: Vec<StatusBarItemConfig>,
        cx: &mut Context<Self>,
    ) {
        let normalized = normalize_status_bar_items(&items);

        if self.preferences.status_bar_items == normalized {
            return;
        }

        self.preferences.status_bar_items = normalized.clone();

        self.persist_preferences(AppPreferencesPatch {
            status_bar_items: Some(normalized),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);
    }

    pub fn set_default_provider_id(
        &mut self,
        provider_id: ProviderId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let Some(provider) = self.provider_by_id(&provider_id) else {
            bail!("provider not found");
        };

        if !provider.enabled {
            bail!("enable the provider before setting it as default");
        }

        if self.preferences.default_provider_id == provider_id {
            return Ok(());
        }

        self.preferences.default_provider_id = provider_id.clone();

        self.persist_preferences(AppPreferencesPatch {
            default_provider_id: Some(provider_id),
            ..AppPreferencesPatch::default()
        });

        self.notify_if_visible(cx);

        Ok(())
    }

    pub fn save_provider(
        &mut self,
        mut provider: ProviderConfig,
        cx: &mut Context<Self>,
    ) -> Result<ProviderConfig> {
        let trimmed_name = provider.name.trim().to_string();

        if trimmed_name.is_empty() {
            bail!("provider name must not be empty");
        }

        provider.name = trimmed_name;

        let was_enabled = self
            .providers
            .iter()
            .find(|entry| entry.id == provider.id)
            .is_some_and(|entry| entry.enabled);

        if was_enabled && !provider.enabled {
            let remaining_enabled = self
                .providers
                .iter()
                .filter(|entry| entry.id != provider.id && entry.enabled)
                .count();

            if remaining_enabled == 0 {
                bail!("at least one provider must remain enabled");
            }
        }

        let saved = self.bridge.save_provider(&provider, cx)?;

        if let Some(slot) = self.providers.iter_mut().find(|entry| entry.id == saved.id) {
            *slot = saved.clone();
        } else {
            self.providers.push(saved.clone());
        }

        self.providers.sort_by(|left, right| {
            left.sort_order
                .cmp(&right.sort_order)
                .then_with(|| left.id.as_str().cmp(right.id.as_str()))
        });

        self.providers_revision = self.providers_revision.wrapping_add(1);

        self.ensure_valid_default_provider();
        self.notify_if_visible(cx);

        Ok(saved)
    }

    pub fn set_provider_enabled(
        &mut self,
        provider_id: &ProviderId,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Result<ProviderConfig> {
        let Some(mut provider) = self.provider_by_id(provider_id).cloned() else {
            bail!("provider not found");
        };

        if provider.enabled == enabled {
            return Ok(provider);
        }

        provider.enabled = enabled;

        self.save_provider(provider, cx)
    }

    pub fn delete_provider(
        &mut self,
        provider_id: &ProviderId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let Some(target) = self.provider_by_id(provider_id).cloned() else {
            bail!("provider not found");
        };

        if target.is_builtin {
            bail!("built-in providers cannot be deleted");
        }

        if target.enabled {
            let remaining_enabled = self
                .providers
                .iter()
                .filter(|entry| &entry.id != provider_id && entry.enabled)
                .count();

            if remaining_enabled == 0 {
                bail!("at least one provider must remain enabled");
            }
        }

        self.bridge.delete_provider(provider_id, cx)?;

        self.providers.retain(|entry| &entry.id != provider_id);
        self.provider_statuses.remove(provider_id);
        self.provider_model_caches.remove(provider_id);
        self.refreshing_model_providers.remove(provider_id);

        self.providers_revision = self.providers_revision.wrapping_add(1);

        self.ensure_valid_default_provider();
        self.notify_if_visible(cx);

        Ok(())
    }

    pub fn reset_builtin_provider(
        &mut self,
        provider_id: &ProviderId,
        cx: &mut Context<Self>,
    ) -> Result<ProviderConfig> {
        let restored = self.bridge.reset_builtin_provider(provider_id, cx)?;

        if let Some(slot) = self
            .providers
            .iter_mut()
            .find(|entry| entry.id == restored.id)
        {
            *slot = restored.clone();
        } else {
            self.providers.push(restored.clone());
        }

        self.providers_revision = self.providers_revision.wrapping_add(1);

        self.ensure_valid_default_provider();
        self.notify_if_visible(cx);

        Ok(restored)
    }

    pub fn set_global_env(
        &mut self,
        env: Vec<ProviderEnvVar>,
        cx: &mut Context<Self>,
    ) -> Result<Vec<ProviderEnvVar>> {
        let saved = self.bridge.set_global_env(&env, cx)?;

        self.global_env = saved.clone();

        self.notify_if_visible(cx);

        Ok(saved)
    }

    pub fn apply_provider_status(
        &mut self,
        snapshot: ProviderStatusSnapshot,
        cx: &mut Context<Self>,
    ) {
        if let Some(models) = &snapshot.discovered_models
            && !models.is_empty()
        {
            self.provider_model_caches
                .insert(snapshot.provider_id.clone(), models.clone());

            self.providers_revision = self.providers_revision.wrapping_add(1);
        }

        self.providers_last_checked_ms = Some(
            self.providers_last_checked_ms
                .map_or(snapshot.checked_at_ms, |prev| {
                    prev.max(snapshot.checked_at_ms)
                }),
        );

        self.provider_statuses
            .insert(snapshot.provider_id.clone(), snapshot);

        self.notify_if_visible(cx);
    }

    pub fn apply_provider_statuses(
        &mut self,
        snapshots: Vec<ProviderStatusSnapshot>,
        cx: &mut Context<Self>,
    ) {
        for snapshot in snapshots {
            if let Some(models) = &snapshot.discovered_models
                && !models.is_empty()
            {
                self.provider_model_caches
                    .insert(snapshot.provider_id.clone(), models.clone());

                self.providers_revision = self.providers_revision.wrapping_add(1);
            }

            self.providers_last_checked_ms = Some(
                self.providers_last_checked_ms
                    .map_or(snapshot.checked_at_ms, |prev| {
                        prev.max(snapshot.checked_at_ms)
                    }),
            );

            self.provider_statuses
                .insert(snapshot.provider_id.clone(), snapshot);
        }

        self.notify_if_visible(cx);
    }

    pub fn set_provider_models_refreshing(
        &mut self,
        provider_id: ProviderId,
        refreshing: bool,
        cx: &mut Context<Self>,
    ) {
        let changed = if refreshing {
            self.refreshing_model_providers.insert(provider_id)
        } else {
            self.refreshing_model_providers.remove(&provider_id)
        };

        if changed {
            self.providers_revision = self.providers_revision.wrapping_add(1);

            self.notify_if_visible(cx);
        }
    }

    pub fn set_provider_discovered_models(
        &mut self,
        provider_id: ProviderId,
        models: Vec<DiscoveredProviderModel>,
        cx: &mut Context<Self>,
    ) {
        if !models.is_empty() && self.provider_model_caches.get(&provider_id) != Some(&models) {
            self.provider_model_caches.insert(provider_id, models);

            self.providers_revision = self.providers_revision.wrapping_add(1);

            self.notify_if_visible(cx);
        }
    }

    fn ensure_valid_default_provider(&mut self) {
        let current_valid = self
            .providers
            .iter()
            .any(|entry| entry.enabled && entry.id == self.preferences.default_provider_id);

        if current_valid {
            return;
        }

        if let Some(replacement) = self
            .providers
            .iter()
            .find(|entry| entry.enabled)
            .map(|entry| entry.id.clone())
        {
            self.preferences.default_provider_id = replacement.clone();

            self.persist_preferences(AppPreferencesPatch {
                default_provider_id: Some(replacement),
                ..AppPreferencesPatch::default()
            });
        }
    }

    pub fn toggle_status_bar_item(&mut self, id: StatusBarItemId, cx: &mut Context<Self>) {
        let mut items = normalize_status_bar_items(&self.preferences.status_bar_items);

        if let Some(entry) = items.iter_mut().find(|entry| entry.id == id) {
            entry.visible = !entry.visible;
        }

        self.set_status_bar_items(items, cx);
    }

    fn apply_nav_target(&mut self, target: NavTarget, cx: &mut Context<Self>) {
        self.active_surface = target.surface;

        if let Some(ws_id) = target.workspace_id
            && self.workspaces.iter().any(|ws| ws.id == ws_id)
        {
            self.active_workspace_id = Some(ws_id);
        }

        self.active_terminal_id = target.terminal_id.filter(|id| {
            self.terminals
                .iter()
                .any(|term| &term.id == id && term.is_workspace_tab())
        });

        self.active_chat_id = if self.active_terminal_id.is_some() {
            None
        } else {
            target
                .chat_id
                .filter(|id| self.chats.iter().any(|chat| &chat.chat_id == id))
        };

        if let Some(chat_id) = &self.active_chat_id {
            self.last_evicted_chat_id = self.background_views.touch(chat_id.clone());

            self.clear_foreground_chat_unread();
        }

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: Some(self.active_workspace_id.clone()),
            active_chat_id: Some(self.active_chat_id.clone()),
            active_terminal_id: Some(self.active_terminal_id.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_if_visible(cx);
    }

    fn current_nav_target(&self) -> NavTarget {
        NavTarget {
            surface: self.active_surface,
            workspace_id: self.active_workspace_id.clone(),
            chat_id: self.active_chat_id.clone(),
            terminal_id: self.active_terminal_id.clone(),
        }
    }

    fn persist_preferences(&self, patch: AppPreferencesPatch) {
        let _ = self.bridge.patch_app_state(Some(patch), None);
    }

    fn persist_desktop_ui(&self, patch: DesktopUiStatePatch) {
        let _ = self.bridge.patch_app_state(None, Some(patch));
    }

    fn notify_if_visible(&self, cx: &mut Context<Self>) {
        if self.window_visible {
            cx.notify();
        }
    }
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

fn chat_tab_order_key(chat_id: &ChatId) -> String {
    format!("{CHAT_TAB_ORDER_PREFIX}{}", chat_id.as_str())
}

fn terminal_tab_order_key(terminal_id: &TerminalId) -> String {
    format!("{TERMINAL_TAB_ORDER_PREFIX}{}", terminal_id.as_str())
}

fn parse_chat_tab_order_key(raw: &str) -> Option<&str> {
    if raw.starts_with(TERMINAL_TAB_ORDER_PREFIX) {
        return None;
    }

    Some(raw.strip_prefix(CHAT_TAB_ORDER_PREFIX).unwrap_or(raw))
}

fn clamp_terminal_drawer_height(height: u32) -> u32 {
    if height == 0 {
        return DEFAULT_TERMINAL_DRAWER_HEIGHT;
    }

    height.clamp(MIN_TERMINAL_DRAWER_HEIGHT, MAX_TERMINAL_DRAWER_HEIGHT)
}

fn apply_workspace_tab_order(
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

pub fn sync_ui_labels(cx: &mut App) {
    UiLabels::set(
        cx,
        UiLabels {
            menu_cut: tr!(cx, "menu.cut"),
            menu_copy: tr!(cx, "menu.copy"),
            menu_paste: tr!(cx, "menu.paste"),
            menu_select_all: tr!(cx, "menu.select_all"),
            font_search_placeholder: tr!(cx, "settings.font_search_placeholder"),
            font_system_default: tr!(cx, "settings.font_system_default"),
            font_default_with_name: tr!(cx, "settings.font_default_with_name"),
            font_refresh: tr!(cx, "settings.font_refresh"),
            font_no_results: tr!(cx, "settings.font_no_results"),
            font_loading: tr!(cx, "settings.font_loading"),
            font_not_installed: tr!(cx, "settings.font_not_installed"),
            font_group_recommended: tr!(cx, "settings.font_group_recommended"),
            font_group_all: tr!(cx, "settings.font_group_all"),
        },
    );
}

pub fn text_rendering_mode_for_antialiasing(mode: FontAntialiasing) -> TextRenderingMode {
    match mode {
        FontAntialiasing::Subpixel => TextRenderingMode::Subpixel,
        FontAntialiasing::Grayscale => TextRenderingMode::Grayscale,
        FontAntialiasing::Off => TextRenderingMode::Aliased,
    }
}

fn resolve_theme_from_file(
    file: &CustomThemeFile,
    appearance: ThemeAppearance,
    contrast: ThemeContrast,
    accent_override: Option<&str>,
    diff_palette: DiffPalettePreference,
    motion: MotionConfig,
    typography: TypographyScale,
) -> Theme {
    let variant = match appearance {
        ThemeAppearance::Light => file
            .variants
            .light
            .as_ref()
            .or(file.variants.dark.as_ref())
            .expect("theme has at least one variant"),
        ThemeAppearance::Dark => file
            .variants
            .dark
            .as_ref()
            .or(file.variants.light.as_ref())
            .expect("theme has at least one variant"),
    };

    let colors = &variant.colors;
    let bg_frame = if parse_css_color(&colors.bg_sidebar).is_some() {
        Some(colors.bg_sidebar.as_str())
    } else {
        Some(colors.bg_app.as_str())
    };

    let mode = match appearance {
        ThemeAppearance::Light => ThemeMode::Light,
        ThemeAppearance::Dark => ThemeMode::Dark,
    };

    let mapped_diff_palette = match diff_palette {
        DiffPalettePreference::FollowTheme => DiffPalette::FollowTheme,
        DiffPalettePreference::GithubClassic => DiffPalette::GithubClassic,
        DiffPalettePreference::HighContrast => DiffPalette::HighContrast,
        DiffPalettePreference::ColorblindSafe => DiffPalette::ColorblindSafe,
    };

    let diff = variant.diff.as_ref().map(|d| ThemeDiffSpec {
        add_bg: d.add_bg.as_deref(),
        add_gutter: d.add_gutter.as_deref(),
        add_fg: d.add_fg.as_deref(),
        del_bg: d.del_bg.as_deref(),
        del_gutter: d.del_gutter.as_deref(),
        del_fg: d.del_fg.as_deref(),
    });

    Theme::from_spec(ThemeSpec {
        id: file.id.as_str(),
        name: file.name.as_str(),
        mode,
        contrast,
        colors: ThemeColorSpec {
            bg_frame,
            bg_canvas: Some(colors.bg_panel.as_str()),
            bg_control: colors.bg_elevated.as_deref(),
            bg_code: variant.code.as_ref().and_then(|c| c.bg.as_deref()),
            fg_primary: Some(colors.fg_primary.as_str()),
            fg_muted: colors.fg_muted.as_deref(),
            border_subtle: colors.border_subtle.as_deref(),
            border_strong: colors.border_strong.as_deref(),
            accent: Some(colors.accent.as_str()),
            accent_fg: colors.accent_fg.as_deref(),
            accent_soft: colors.accent_soft.as_deref(),
            ok: colors.ok.as_deref(),
            warn: colors.warn.as_deref(),
            danger: colors.danger.as_deref(),
        },
        accent_override,
        diff,
        diff_palette: mapped_diff_palette,
        code_theme: variant.code.as_ref().and_then(|c| c.shiki_theme.as_deref()),
        motion,
        typography,
    })
}

fn contrast_from_preference(pref: ThemeContrastPreference) -> ThemeContrast {
    match pref {
        ThemeContrastPreference::Default => ThemeContrast::Default,
        ThemeContrastPreference::Strong => ThemeContrast::Strong,
    }
}

fn contrast_to_preference(contrast: ThemeContrast) -> ThemeContrastPreference {
    match contrast {
        ThemeContrast::Default => ThemeContrastPreference::Default,
        ThemeContrast::Strong => ThemeContrastPreference::Strong,
    }
}

/// Parses a POSIX or BCP-47 locale tag into a supported UI locale.
pub fn parse_locale_tag(raw: &str) -> ResolvedLocale {
    let trimmed = raw.trim().trim_matches(|ch| matches!(ch, '"' | '\'' | ','));

    let base = trimmed
        .split(['.', '@'])
        .next()
        .unwrap_or("")
        .replace('_', "-")
        .to_ascii_lowercase();

    if base == "zh" || base.starts_with("zh-") {
        ResolvedLocale::ZhCn
    } else {
        ResolvedLocale::En
    }
}

/// Queries the host operating system's preferred user UI locale.
pub fn detect_os_system_locale() -> ResolvedLocale {
    if let Some(tag) = detect_platform_locale_tag() {
        return parse_locale_tag(&tag);
    }

    if let Some(tag) = detect_env_locale_tag() {
        return parse_locale_tag(&tag);
    }

    ResolvedLocale::En
}

fn initial_system_locale() -> ResolvedLocale {
    // Keep unit tests deterministic regardless of host OS language while
    // probing the live OS locale in desktop builds.
    #[cfg(test)]
    {
        ResolvedLocale::En
    }

    #[cfg(not(test))]
    {
        detect_os_system_locale()
    }
}

fn detect_env_locale_tag() -> Option<String> {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = env::var(key) {
            let trimmed = value.trim();

            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("c") && trimmed != "POSIX" {
                return Some(trimmed.to_string());
            }
        }
    }

    None
}

#[cfg(target_os = "windows")]
fn detect_platform_locale_tag() -> Option<String> {
    // kernel32::GetUserDefaultLocaleName returns a NUL-terminated BCP-47 tag (up to 85 UTF-16 units).
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserDefaultLocaleName(lp_locale_name: *mut u16, cch_locale_name: i32) -> i32;
    }

    let mut buffer = [0u16; 85];

    // SAFETY: `buffer` is valid writable storage for `buffer.len()` UTF-16 code units.
    let written = unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), buffer.len() as i32) };

    if written <= 1 {
        return None;
    }

    let len = (written as usize).saturating_sub(1).min(buffer.len());

    Some(String::from_utf16_lossy(&buffer[..len]))
}

#[cfg(target_os = "macos")]
fn detect_platform_locale_tag() -> Option<String> {
    use std::process::Command;

    let output = Command::new("defaults")
        .args(["read", "-g", "AppleLanguages"])
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);

    for line in stdout.lines() {
        let candidate = line
            .trim()
            .trim_matches(|ch| matches!(ch, '(' | ')' | '"' | '\'' | ','));

        if !candidate.is_empty() {
            return Some(candidate.to_string());
        }
    }

    None
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn detect_platform_locale_tag() -> Option<String> {
    None
}

fn normalize_workspace_path_key(raw: &str) -> String {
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
