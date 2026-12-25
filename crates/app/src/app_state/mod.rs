//! Narrow desktop shell state store coordinating workspaces, chat summaries, navigation history,
//! background view LRU eviction, and persisted preferences.

#[cfg(test)]
pub use self::models::MAX_CACHED_BACKGROUND_VIEWS;
pub use self::models::{
    ActiveSurface, BackgroundViewLru, ChatActivitySummary, ChatSummary, DESKTOP_UI_STATE_KEY,
    DesktopUiState, DesktopUiStatePatch, NavHistory, NavTarget, PersistedAppState,
    RIGHT_PANEL_DEFAULT_RATIO, ResolvedTabSlot, RightPanelSizing, SIDEBAR_DEFAULT_WIDTH,
    SIDEBAR_MAX_WIDTH, SIDEBAR_MIN_WIDTH, TerminalRuntimeState, TerminalSummary, WorkspaceTabRef,
    clamp_sidebar_width, display_chat_title, format_relative_time, is_chat_busy,
    next_relative_time_refresh_delay_ms, relative_time_bucket, resolve_right_panel_split_bounds,
    resolve_workspace_tab_slots, resolve_workspace_tabs, terminal_display_title,
};
#[cfg(test)]
pub use self::right_panel::AuxTabId;
pub use self::right_panel::{AuxTab, AuxTabType, ChatRightPanelState, SideChatEntry};
pub use self::slices::{
    ActiveContentSlice, ComposerPrefsSlice, ShellLayoutSlice, SidebarProviderSummary, SidebarSlice,
    StatusBarPrefsSlice, TopbarSlice,
};
pub use self::stores::{
    BotAutomationsStore, BotItemsStore, ProviderHealthStore, QuotaStore, TokenUsageStore,
};
#[cfg(test)]
pub use self::theme_locale::parse_locale_tag;
pub use self::theme_locale::{
    detect_os_system_locale, sync_ui_labels, text_rendering_mode_for_antialiasing,
};

mod bots;
mod chats;
mod host_sync;
mod models;
mod right_panel;
mod settings;
mod slices;
mod stores;
mod terminals;
mod theme_locale;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use gpui::{
    App, AppContext, BorrowAppContext, Context, Entity, Global, SharedString, Task,
    WindowAppearance,
};
use nmd_base::FieldPatch;
use nmd_base::id::{ChatId, ProviderId, TerminalId, TranscriptItemId, WorkspaceId};
use nmd_chat::usage::RefreshTokenUsageOptions;
use nmd_chat::workspace::sort_mcp_servers;
use nmd_i18n::{ResolvedLocale, UiLocale};
use nmd_platform::fonts::probe_installed_font_families;
use nmd_protocol::bot::BotCatalogSnapshot;
use nmd_protocol::chat::StoredComposerDraft;
use nmd_protocol::provider::{DiscoveredProviderModel, ProviderStatusSnapshot};
use nmd_protocol::state::FrameRateLimit;
use nmd_protocol::terminal::TerminalProfile;
use nmd_protocol::theme::ThemeAppearance;
use nmd_protocol::workspace::{ExternalChatSyncStatus, WorkspaceType};
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::preferences::{
    AppPreferences, AppPreferencesPatch, LocalePreference, ThemePreference,
};
use nmd_storage::provider::{ProviderConfig, ProviderEnvVar};
use nmd_storage::records::{RepoScriptTrustRecord, WorkspaceConfig};
use nmd_storage::theme::{CustomThemeFile, builtin_themes};
use nmd_terminal::{merge_profiles, resolve_effective_default_profile};
use nmd_ui::{
    DEFAULT_MONO_FONT_CANDIDATES, DEFAULT_UI_FONT_CANDIDATES, MotionConfig, SystemFontCatalogStore,
    ThemeContrast, TypographyScale, default_mono_font_family, default_ui_font_family,
    is_dark_window, resolve_default_mono_font_family, resolve_default_mono_font_family_with,
    resolve_default_ui_font_family, resolve_default_ui_font_family_with,
    system_font_catalog_snapshot,
};
use uuid::Uuid;

use self::models::{
    apply_workspace_tab_order, clamp_terminal_drawer_height, count_closable_workspace_tabs,
    hydrate_right_panel_sizing, normalize_workspace_path_key, partition_pinned_first,
};
use self::theme_locale::{
    contrast_from_preference, initial_system_locale, resolve_theme_from_file,
};
use crate::app_runtime::{AppRuntime, HydratedShellState, RestoredWorkspaceData, now_ms};
use crate::menus::refresh_app_menus;
#[cfg(test)]
use crate::notifications::DesktopNotificationSink;
#[cfg(not(test))]
use crate::notifications::dismiss_os_notification;
use crate::shortcuts::apply_keybindings;
use crate::window::PersistedWindowBounds;

pub const HIDDEN_PUBLISHER_COALESCE_MS: u64 = 150;

#[cfg(target_os = "windows")]
pub(crate) const WINDOWS_CAPTION_FONT_CANDIDATES: &[&str] =
    &["Segoe Fluent Icons", "Segoe MDL2 Assets"];

/// Lightweight startup font probe results for default UI/mono families (and Windows caption
/// glyph font), resolved via targeted OS lookups without enumerating the full system font catalog.
pub struct PlatformFontDefaults {
    pub default_ui_font_family: SharedString,
    pub default_mono_font_family: SharedString,
    #[cfg(target_os = "windows")]
    pub windows_caption_font: Option<&'static str>,
    pub resolved: bool,
    probe_started: bool,
    _probe_task: Option<Task<()>>,
}

impl Default for PlatformFontDefaults {
    fn default() -> Self {
        Self {
            default_ui_font_family: SharedString::new_static(default_ui_font_family()),
            default_mono_font_family: SharedString::new_static(default_mono_font_family()),
            #[cfg(target_os = "windows")]
            windows_caption_font: None,
            resolved: false,
            probe_started: false,
            _probe_task: None,
        }
    }
}

impl Global for PlatformFontDefaults {}

/// Launches a lightweight background OS probe for only the startup default font candidates
/// (UI, monospace, and Windows caption glyph font).
///
/// On Windows and macOS this queries only those 4-6 names directly via DirectWrite / CoreText
/// so full system font enumeration (`ensure_system_fonts_loaded`) stays lazy until Settings opens.
/// On platforms without a fast targeted probe (e.g. Linux), falls back to the background catalog scan.
pub fn probe_platform_default_fonts_async(cx: &mut App) {
    if !cx.has_global::<PlatformFontDefaults>() {
        cx.set_global(PlatformFontDefaults::default());
    }

    let should_start = {
        let state = cx.global_mut::<PlatformFontDefaults>();

        if state.probe_started || state.resolved {
            false
        } else {
            state.probe_started = true;
            true
        }
    };

    if !should_start {
        return;
    }

    let bg_task = cx.background_spawn(async move {
        let mut candidates: Vec<&'static str> = Vec::with_capacity(
            DEFAULT_UI_FONT_CANDIDATES.len() + DEFAULT_MONO_FONT_CANDIDATES.len() + 2,
        );
        candidates.extend_from_slice(DEFAULT_UI_FONT_CANDIDATES);
        candidates.extend_from_slice(DEFAULT_MONO_FONT_CANDIDATES);
        #[cfg(target_os = "windows")]
        candidates.extend_from_slice(WINDOWS_CAPTION_FONT_CANDIDATES);
        let flags = probe_installed_font_families(&candidates)?;

        let ui_len = DEFAULT_UI_FONT_CANDIDATES.len();
        let mono_len = DEFAULT_MONO_FONT_CANDIDATES.len();

        let ui_flags = &flags[..ui_len];
        let mono_flags = &flags[ui_len..ui_len + mono_len];

        let next_ui = DEFAULT_UI_FONT_CANDIDATES
            .iter()
            .zip(ui_flags.iter().copied())
            .find_map(|(&name, installed)| {
                (name.starts_with('.') || installed).then(|| SharedString::new_static(name))
            })
            .unwrap_or_else(|| SharedString::new_static(default_ui_font_family()));

        let next_mono = DEFAULT_MONO_FONT_CANDIDATES
            .iter()
            .zip(mono_flags.iter().copied())
            .find_map(|(&name, installed)| {
                (name.starts_with('.') || installed).then(|| SharedString::new_static(name))
            })
            .unwrap_or_else(|| SharedString::new_static(default_mono_font_family()));

        #[cfg(target_os = "windows")]
        let next_caption = {
            let caption_flags = &flags[ui_len + mono_len..];
            WINDOWS_CAPTION_FONT_CANDIDATES
                .iter()
                .zip(caption_flags.iter().copied())
                .find_map(|(&name, installed)| installed.then_some(name))
        };

        #[cfg(target_os = "windows")]
        {
            Some((next_ui, next_mono, next_caption))
        }

        #[cfg(not(target_os = "windows"))]
        {
            Some((next_ui, next_mono))
        }
    });

    let task = cx.spawn(async move |cx| {
        let probed = bg_task.await;

        cx.update(|cx| {
            if let Some(resolved) = probed {
                #[cfg(target_os = "windows")]
                let (next_ui, next_mono, next_caption) = resolved;
                #[cfg(not(target_os = "windows"))]
                let (next_ui, next_mono) = resolved;

                cx.update_global::<PlatformFontDefaults, _>(|state, _cx| {
                    state.default_ui_font_family = next_ui;
                    state.default_mono_font_family = next_mono;

                    #[cfg(target_os = "windows")]
                    {
                        state.windows_caption_font = next_caption;
                    }

                    state.resolved = true;
                    state._probe_task = None;
                });
            } else {
                // Platforms without a fast targeted probe (e.g. Linux) fall back to the
                // background full catalog scan.
                cx.global_mut::<PlatformFontDefaults>()._probe_task = None;
                nmd_ui::ensure_system_fonts_loaded(cx, false);
            }
        });
    });

    let state = cx.global_mut::<PlatformFontDefaults>();

    if !state.resolved {
        state._probe_task = Some(task);
    }
}

fn publisher_coalesce_ms_for_display(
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

fn effective_coalesce_ms(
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

/// Deferred scroll target queued when opening a conversation from global content search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingChatJump {
    pub chat_id: ChatId,
    pub item_id: TranscriptItemId,
    pub seq: Option<i64>,
    pub turn: Option<u32>,
}

/// Domain mask specifying which narrow `AppState` revision counters advance on a mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StateChange(u16);

impl StateChange {
    pub(super) const EMPTY: Self = Self(0);

    pub(super) const SETTINGS: Self = Self(1 << 0);

    pub(super) const CHATS_CATALOG: Self = Self(1 << 1);

    pub(super) const FEED: Self = Self(1 << 2);

    pub(super) const TERMINALS: Self = Self(1 << 3);

    pub(super) const LAYOUT: Self = Self(1 << 4);

    pub(super) const BOTS: Self = Self(1 << 5);

    pub(super) const ALL: Self = Self(0b0011_1111);

    pub(super) const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(super) const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub(super) const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

/// Notice displayed in the Provider settings Models section after a discovery attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderModelNotice {
    FallbackWarning(String),
    FetchError(String),
}

/// Controls whether removing a workspace also purges its persisted SQLite records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceRemovalMode {
    DeleteWithData,
    RemoveOnly,
}

/// Top-level GPUI metadata store backing the desktop shell.
pub struct AppState {
    runtime: AppRuntime,
    workspaces: Vec<WorkspaceConfig>,
    bot_home_workspaces: Vec<WorkspaceConfig>,
    removed_workspaces: Vec<WorkspaceConfig>,
    providers: Vec<ProviderConfig>,
    global_env: Vec<ProviderEnvVar>,
    provider_model_caches: BTreeMap<ProviderId, Vec<DiscoveredProviderModel>>,
    providers_revision: u64,
    provider_health_store: Entity<ProviderHealthStore>,
    quota_store: Entity<QuotaStore>,
    token_usage_store: Entity<TokenUsageStore>,
    bot_items_store: Entity<BotItemsStore>,
    bot_automations_store: Entity<BotAutomationsStore>,
    last_quota_focus_check_ms: u64,
    bot_catalog: Arc<BotCatalogSnapshot>,
    bots_revision: u64,
    bot_catalog_watch_task: Option<Task<()>>,
    host_events_watch_task: Option<Task<()>>,
    chats: Vec<ChatSummary>,
    terminals: Vec<TerminalSummary>,
    detected_terminal_profiles: Vec<TerminalProfile>,
    terminal_prefs_revision: u64,
    external_sync_statuses: HashMap<ChatId, ExternalChatSyncStatus>,
    collapsed_workspaces: Vec<WorkspaceId>,
    workspace_tab_order: BTreeMap<WorkspaceId, Vec<String>>,
    active_workspace_id: Option<WorkspaceId>,
    active_chat_id: Option<ChatId>,
    active_terminal_id: Option<TerminalId>,
    terminal_drawer_height: u32,
    active_surface: ActiveSurface,
    sidebar_open: bool,
    sidebar_width: f32,
    right_panel_sizing: RightPanelSizing,
    right_panels: HashMap<ChatId, ChatRightPanelState>,
    drafts: HashMap<ChatId, StoredComposerDraft>,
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
    pending_warm_chats: HashSet<ChatId>,
    #[cfg(test)]
    notification_sink: Option<DesktopNotificationSink>,

    /// Monotonic counter incremented on every non-layout-drag store mutation so observers can
    /// skip expensive slice projections during 120Hz sidebar/drawer live drags in O(1).
    data_revision: u64,

    /// Monotonic counter incremented on preferences, themes, providers, MCP, terminal profiles,
    /// shortcuts, remote settings, onboarding, runtime readiness, and workspace config changes.
    settings_revision: u64,

    /// Monotonic counter incremented on structural chat catalog changes (create/delete/rename/
    /// archive/hibernate/resume/reopen/import/provider switch), excluding live streaming activity.
    chats_catalog_revision: u64,

    /// Monotonic counter incremented on mutations visible to `FeedView` (surface, workspaces,
    /// and chat catalog or activity updates), excluding terminal-only and unrelated settings churn.
    feed_revision: u64,

    sidebar_width_revision: u64,
    drawer_height_revision: u64,
    right_panel_revision: u64,
    right_panel_width_revision: u64,
    pending_chat_jump: Option<PendingChatJump>,
    pending_jump_revision: u64,
    pending_terminal_meta_writes: HashMap<TerminalId, (String, String, String)>,
    terminal_meta_flush_task: Option<Task<()>>,
    _platform_font_defaults_sub: gpui::Subscription,
    _font_catalog_sub: gpui::Subscription,
}

impl AppState {
    pub fn hydrate(
        runtime: AppRuntime,
        hydrated: HydratedShellState,
        system_appearance: WindowAppearance,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut workspaces = hydrated.workspaces;
        partition_pinned_first(&mut workspaces, |ws| ws.pinned);
        let bot_home_workspaces = hydrated.bot_home_workspaces;
        let removed_workspaces = hydrated.removed_workspaces;

        let providers = hydrated.providers;
        let global_env = hydrated.global_env;
        let provider_model_caches = hydrated.provider_model_caches;
        let mut chats: Vec<ChatSummary> =
            hydrated.chats.into_iter().map(ChatSummary::from).collect();

        let workspace_roots: HashMap<&WorkspaceId, &str> = workspaces
            .iter()
            .filter(|ws| !ws.root_path.trim().is_empty())
            .map(|ws| (&ws.id, ws.root_path.as_str()))
            .collect();

        // Always reset workspace terminals to their workspace root on app restart;
        // runtime CWD changes stay in memory for the lifetime of the running session.
        let terminals: Vec<TerminalSummary> = hydrated
            .terminals
            .into_iter()
            .map(|record| {
                let mut summary = TerminalSummary::from(record);
                if let Some(&root) = workspace_roots.get(&summary.workspace_id) {
                    summary.cwd = root.to_string();
                }
                summary
            })
            .collect();

        let ui_state = hydrated.persisted_app_state.desktop_ui;
        let preferences = hydrated.persisted_app_state.preferences;

        let drafts: HashMap<ChatId, StoredComposerDraft> = hydrated
            .persisted_app_state
            .drafts
            .into_iter()
            .filter(|(_, draft)| !draft.is_empty())
            .collect();

        let custom_themes = hydrated.custom_themes;
        let mcp_servers = hydrated.mcp_servers;
        let repo_script_trusts = hydrated.repo_script_trusts;

        let sidebar_open = !ui_state.sidebar_collapsed;

        let sidebar_width = clamp_sidebar_width(ui_state.sidebar_width as f32);
        let right_panel_sizing =
            hydrate_right_panel_sizing(ui_state.right_panel_width_bps, ui_state.right_panel_width);
        let terminal_drawer_height = clamp_terminal_drawer_height(ui_state.terminal_drawer_height);
        let window_bounds = ui_state.window_bounds;

        let has_existing_user_data =
            !workspaces.is_empty() || !chats.is_empty() || !provider_model_caches.is_empty();
        let onboarding_completed = ui_state.onboarding_completed || has_existing_user_data;
        let should_persist_legacy_onboarding =
            !ui_state.onboarding_completed && has_existing_user_data;
        let mut collapsed_workspaces = ui_state.collapsed_workspace_ids;
        collapsed_workspaces.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        collapsed_workspaces.dedup();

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
                .or_else(|| {
                    chats
                        .iter()
                        .find(|chat| workspaces.iter().any(|ws| ws.id == chat.workspace_id))
                        .or_else(|| chats.first())
                        .map(|chat| chat.chat_id.clone())
                })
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
                ui_state.active_workspace_id.filter(|id| {
                    workspaces.iter().any(|ws| &ws.id == id)
                        || bot_home_workspaces.iter().any(|ws| &ws.id == id)
                })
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

        let (default_ui_font_family, default_mono_font_family) = if let Some(defaults) = cx
            .try_global::<PlatformFontDefaults>()
            .filter(|d| d.resolved)
        {
            (
                defaults.default_ui_font_family.clone(),
                defaults.default_mono_font_family.clone(),
            )
        } else if let (Some(catalog), _) = system_font_catalog_snapshot(cx) {
            (
                resolve_default_ui_font_family_with(|name| catalog.contains_case_insensitive(name)),
                resolve_default_mono_font_family_with(|name| {
                    catalog.contains_case_insensitive(name)
                }),
            )
        } else {
            (
                resolve_default_ui_font_family(&[]),
                resolve_default_mono_font_family(&[]),
            )
        };

        let _platform_font_defaults_sub = cx.observe_global::<PlatformFontDefaults>(|this, cx| {
            let Some(defaults) = cx
                .try_global::<PlatformFontDefaults>()
                .filter(|d| d.resolved)
            else {
                return;
            };

            let next_ui = defaults.default_ui_font_family.clone();
            let next_mono = defaults.default_mono_font_family.clone();
            this.apply_resolved_default_fonts(next_ui, next_mono, cx);
        });

        let _font_catalog_sub = cx.observe_global::<SystemFontCatalogStore>(|this, cx| {
            let (Some(catalog), _) = system_font_catalog_snapshot(cx) else {
                return;
            };

            let next_ui =
                resolve_default_ui_font_family_with(|name| catalog.contains_case_insensitive(name));
            let next_mono = resolve_default_mono_font_family_with(|name| {
                catalog.contains_case_insensitive(name)
            });
            this.apply_resolved_default_fonts(next_ui, next_mono, cx);
        });

        let initial_contrast = contrast_from_preference(preferences.theme_contrast);
        let provider_health_store = cx.new(|_| ProviderHealthStore::new());
        let quota_store =
            cx.new(|_| QuotaStore::new(runtime.clone(), preferences.quota_display_mode));
        let token_usage_store = cx.new(|_| TokenUsageStore::new(runtime.clone()));
        let bot_items_store = cx.new(|_| BotItemsStore::new());
        let bot_automations_store = cx.new(|_| BotAutomationsStore::new());

        let store = Self {
            runtime,
            workspaces,
            bot_home_workspaces,
            removed_workspaces,
            providers,
            global_env,
            provider_model_caches,
            providers_revision: 0,
            provider_health_store,
            quota_store,
            token_usage_store,
            bot_items_store,
            bot_automations_store,
            last_quota_focus_check_ms: 0,
            bot_catalog: Arc::new(BotCatalogSnapshot::default()),
            bots_revision: 0,
            bot_catalog_watch_task: None,
            host_events_watch_task: None,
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
            right_panel_sizing,
            right_panels: HashMap::new(),
            drafts,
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
            pending_warm_chats: HashSet::new(),
            #[cfg(test)]
            notification_sink: None,
            data_revision: 0,
            settings_revision: 0,
            chats_catalog_revision: 0,
            feed_revision: 0,
            sidebar_width_revision: 0,
            drawer_height_revision: 0,
            right_panel_revision: 0,
            right_panel_width_revision: 0,
            pending_chat_jump: None,
            pending_jump_revision: 0,
            pending_terminal_meta_writes: HashMap::new(),
            terminal_meta_flush_task: None,
            _platform_font_defaults_sub,
            _font_catalog_sub,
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

    pub fn runtime(&self) -> &AppRuntime {
        &self.runtime
    }

    /// Stores a deferred transcript jump target without emitting an extra notification, allowing
    /// callers to combine chat activation and jump queuing inside a single `store.update`.
    pub fn queue_chat_jump(
        &mut self,
        chat_id: ChatId,
        item_id: TranscriptItemId,
        seq: Option<i64>,
        turn: Option<u32>,
    ) {
        self.pending_chat_jump = Some(PendingChatJump {
            chat_id,
            item_id,
            seq,
            turn,
        });

        self.pending_jump_revision = self.pending_jump_revision.wrapping_add(1);
    }

    /// Consumes the pending jump request if it targets `chat_id`.
    pub fn take_pending_chat_jump(&mut self, chat_id: &ChatId) -> Option<PendingChatJump> {
        let matches = self
            .pending_chat_jump
            .as_ref()
            .is_some_and(|pending| &pending.chat_id == chat_id);

        if matches {
            self.pending_chat_jump.take()
        } else {
            None
        }
    }

    /// Monotonic revision incremented on every non-live-drag mutation to `AppState`.
    pub fn data_revision(&self) -> u64 {
        self.data_revision
    }

    /// Monotonic revision incremented on settings, providers, MCP, themes, shortcuts, remote,
    /// runtime status, and workspace config mutations.
    pub fn settings_revision(&self) -> u64 {
        self.settings_revision
    }

    /// Monotonic revision incremented on structural chat catalog mutations (excluding live
    /// streaming activity/timestamp/phase churn).
    pub fn chats_catalog_revision(&self) -> u64 {
        self.chats_catalog_revision
    }

    /// Monotonic revision incremented on mutations that can affect `FeedView` (surface,
    /// workspaces, and chat state).
    pub fn feed_revision(&self) -> u64 {
        self.feed_revision
    }

    /// Monotonic revision incremented on live sidebar width drags.
    pub fn sidebar_width_revision(&self) -> u64 {
        self.sidebar_width_revision
    }

    /// Monotonic revision incremented on live terminal drawer height drags.
    pub fn drawer_height_revision(&self) -> u64 {
        self.drawer_height_revision
    }

    /// Monotonic revision incremented whenever terminal preferences change.
    pub fn terminal_prefs_revision(&self) -> u64 {
        self.terminal_prefs_revision
    }

    pub fn quota_store(&self) -> &Entity<QuotaStore> {
        &self.quota_store
    }

    pub fn token_usage_store(&self) -> &Entity<TokenUsageStore> {
        &self.token_usage_store
    }

    pub fn bot_items_store(&self) -> &Entity<BotItemsStore> {
        &self.bot_items_store
    }

    pub fn bot_automations_store(&self) -> &Entity<BotAutomationsStore> {
        &self.bot_automations_store
    }

    pub fn provider_health_store(&self) -> &Entity<ProviderHealthStore> {
        &self.provider_health_store
    }

    pub fn providers_revision(&self) -> u64 {
        self.providers_revision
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

    pub fn provider_models(&self, provider_id: &ProviderId) -> &[DiscoveredProviderModel] {
        self.provider_model_caches
            .get(provider_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn provider_model_notice<'a>(
        &self,
        provider_id: &ProviderId,
        cx: &'a App,
    ) -> Option<&'a ProviderModelNotice> {
        self.provider_health_store
            .read(cx)
            .model_notice(provider_id)
    }

    pub fn is_provider_models_refreshing(&self, provider_id: &ProviderId, cx: &App) -> bool {
        self.provider_health_store
            .read(cx)
            .is_models_refreshing(provider_id)
    }

    #[cfg(test)]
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
        self.notify_changed(StateChange::SETTINGS, cx);
    }

    pub fn provider_status<'a>(
        &self,
        provider_id: &ProviderId,
        cx: &'a App,
    ) -> Option<&'a ProviderStatusSnapshot> {
        self.provider_health_store.read(cx).status(provider_id)
    }

    pub fn providers_last_checked_ms(&self, cx: &App) -> Option<u64> {
        self.provider_health_store.read(cx).last_checked_ms()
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

    #[cfg(test)]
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

    pub fn background_views(&self) -> &BackgroundViewLru {
        &self.background_views
    }

    pub fn workspace_by_id(&self, id: &WorkspaceId) -> Option<&WorkspaceConfig> {
        self.workspaces
            .iter()
            .find(|ws| &ws.id == id)
            .or_else(|| self.bot_home_workspaces.iter().find(|ws| &ws.id == id))
    }

    pub fn active_workspace(&self) -> Option<&WorkspaceConfig> {
        let id = self.active_workspace_id.as_ref()?;
        self.workspace_by_id(id)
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

    pub fn can_archive_chat_id(&self, chat_id: &ChatId) -> bool {
        self.chats
            .iter()
            .find(|chat| &chat.chat_id == chat_id)
            .is_some_and(ChatSummary::has_content)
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

    pub fn closable_busy_tab_count_in_workspace(&self, workspace_id: &WorkspaceId) -> usize {
        let busy_unpinned_chats = self
            .chats
            .iter()
            .filter(|chat| &chat.workspace_id == workspace_id && !chat.pinned && is_chat_busy(chat))
            .count();
        busy_unpinned_chats + self.busy_terminal_count_in_workspace(workspace_id)
    }

    pub fn closable_tab_count_in_workspace(&self, workspace_id: &WorkspaceId) -> usize {
        count_closable_workspace_tabs(workspace_id, &self.chats, &self.terminals)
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

    #[cfg(test)]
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
        resolve_workspace_tabs(
            workspace_id,
            &self.workspace_tab_order,
            &self.chats,
            &self.terminals,
        )
    }

    pub fn provider_by_id(&self, id: &ProviderId) -> Option<&ProviderConfig> {
        self.providers.iter().find(|provider| &provider.id == id)
    }

    pub(super) fn uncollapse_workspace(&mut self, workspace_id: &WorkspaceId) {
        self.collapsed_workspaces.retain(|id| id != workspace_id);
    }

    #[cfg(test)]
    pub fn is_workspace_collapsed(&self, workspace_id: &WorkspaceId) -> bool {
        self.collapsed_workspaces
            .binary_search_by(|id| id.as_str().cmp(workspace_id.as_str()))
            .is_ok()
    }

    #[cfg(test)]
    pub fn can_go_back(&self) -> bool {
        self.nav_history.can_go_back()
    }

    #[cfg(test)]
    pub fn can_go_forward(&self) -> bool {
        self.nav_history.can_go_forward()
    }

    pub fn mark_runtime_ready(&mut self, outcome: Result<(), String>, cx: &mut Context<Self>) {
        match outcome {
            Ok(()) => {
                self.runtime_ready = true;
                self.runtime_error = None;
                let app_weak = cx.weak_entity();
                self.quota_store.update(cx, |store, cx| {
                    store.start_watchers(app_weak, cx);
                });
                self.token_usage_store.update(cx, |store, cx| {
                    store.start_watchers(cx);
                });
                self.start_bot_watchers(cx);
                self.start_host_event_watcher(cx);
            }
            Err(message) => {
                self.runtime_ready = false;
                self.runtime_error = Some(message);
            }
        }

        self.notify_changed(StateChange::ALL, cx);
    }

    pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.window_visible == visible {
            return;
        }

        self.window_visible = visible;
        self.sync_stream_coalesce();
        self.quota_store
            .update(cx, |store, cx| store.set_window_visible(visible, cx));
        self.token_usage_store
            .update(cx, |store, cx| store.set_window_visible(visible, cx));
        self.bot_items_store
            .update(cx, |store, cx| store.set_window_visible(visible, cx));
        self.bot_automations_store
            .update(cx, |store, cx| store.set_window_visible(visible, cx));
        self.provider_health_store
            .update(cx, |store, cx| store.set_window_visible(visible, cx));

        if visible {
            if self.clear_foreground_chat_unread() {
                self.bump_revisions(StateChange::FEED);
            }
            cx.notify();
        }
    }

    pub fn set_window_active(&mut self, active: bool, cx: &mut Context<Self>) {
        self.window_active = active;
        self.quota_store
            .update(cx, |store, _| store.set_window_active(active));
        self.token_usage_store
            .update(cx, |store, _| store.set_window_active(active));

        if active {
            if self.clear_foreground_chat_unread() {
                self.notify_changed(StateChange::FEED, cx);
            }

            if self.runtime_ready && self.runtime.data_dir().is_some() {
                let now = now_ms();

                if now.saturating_sub(self.last_quota_focus_check_ms) >= 2_000 {
                    self.last_quota_focus_check_ms = now;
                    self.refresh_provider_quotas(None, false, cx);
                    self.refresh_token_usage(RefreshTokenUsageOptions::default(), cx);
                }
            }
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
        self.notify_changed(StateChange::SETTINGS, cx);
    }

    fn sync_stream_coalesce(&self) {
        let coalesce_ms = effective_coalesce_ms(
            self.preferences.frame_rate_limit,
            self.window_visible,
            self.display_refresh_interval,
        );
        self.runtime.set_stream_coalesce_ms(coalesce_ms);
    }

    pub fn set_system_appearance(&mut self, appearance: WindowAppearance, cx: &mut Context<Self>) {
        if self.system_appearance == appearance {
            return;
        }
        self.system_appearance = appearance;
        self.apply_theme(cx);
        self.notify_changed(StateChange::SETTINGS, cx);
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
            window_bounds: FieldPatch::Set(bounds),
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
        self.notify_changed(StateChange::SETTINGS, cx);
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
        );

        let (resolved, diff_theme) = resolve_theme_from_file(
            selected,
            appearance,
            self.contrast,
            self.preferences.accent_color.as_deref(),
            self.preferences.diff_palette,
            motion,
            typography,
        );

        let resolved = resolved
            .with_default_font_families(
                self.default_ui_font_family.clone(),
                self.default_mono_font_family.clone(),
            )
            .with_ui_font_family(self.preferences.ui_font_family.as_deref())
            .with_mono_font_family(self.preferences.mono_font_family.as_deref())
            .with_prose_font_family(self.preferences.chat_font_family.as_deref())
            .with_code_theme(Some(self.preferences.code_theme.as_str()));

        cx.set_text_rendering_mode(text_rendering_mode_for_antialiasing(
            self.preferences.font_antialiasing,
        ));
        cx.set_global(resolved);
        cx.set_global(diff_theme);
    }

    pub fn default_ui_font_family(&self) -> &SharedString {
        &self.default_ui_font_family
    }

    pub fn default_mono_font_family(&self) -> &SharedString {
        &self.default_mono_font_family
    }

    fn apply_resolved_default_fonts(
        &mut self,
        next_ui: SharedString,
        next_mono: SharedString,
        cx: &mut Context<Self>,
    ) {
        if self.default_ui_font_family == next_ui && self.default_mono_font_family == next_mono {
            return;
        }

        let mono_changed = self.default_mono_font_family != next_mono;
        self.default_ui_font_family = next_ui;
        self.default_mono_font_family = next_mono;
        self.apply_theme(cx);

        let change = if mono_changed {
            StateChange::SETTINGS.union(StateChange::TERMINALS)
        } else {
            StateChange::SETTINGS
        };

        self.notify_changed(change, cx);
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
        self.notify_changed(StateChange::LAYOUT, cx);
    }

    pub fn set_sidebar_width_live(&mut self, width: f32, cx: &mut Context<Self>) {
        let clamped = clamp_sidebar_width(width);

        if (self.sidebar_width - clamped).abs() < 0.5 {
            return;
        }

        self.sidebar_width = clamped;
        self.sidebar_width_revision = self.sidebar_width_revision.wrapping_add(1);
        self.notify_layout_only_if_visible(cx);
    }

    pub fn commit_sidebar_width(&mut self, width: f32, cx: &mut Context<Self>) {
        let clamped = clamp_sidebar_width(width);
        self.sidebar_width = clamped;
        self.sidebar_width_revision = self.sidebar_width_revision.wrapping_add(1);
        self.persist_desktop_ui(DesktopUiStatePatch {
            sidebar_width: Some(clamped.round() as u32),
            ..DesktopUiStatePatch::default()
        });
        self.notify_layout_only_if_visible(cx);
    }

    pub fn toggle_workspace_collapsed(
        &mut self,
        workspace_id: &WorkspaceId,
        cx: &mut Context<Self>,
    ) {
        match self
            .collapsed_workspaces
            .binary_search_by(|id| id.as_str().cmp(workspace_id.as_str()))
        {
            Ok(idx) => {
                self.collapsed_workspaces.remove(idx);
            }
            Err(idx) => {
                self.collapsed_workspaces.insert(idx, workspace_id.clone());
            }
        }

        self.persist_desktop_ui(DesktopUiStatePatch {
            collapsed_workspace_ids: Some(self.collapsed_workspaces.clone()),
            ..DesktopUiStatePatch::default()
        });
        self.notify_changed(StateChange::LAYOUT, cx);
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
        self.notify_changed(StateChange::FEED.union(StateChange::LAYOUT), cx);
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
        self.runtime.activate_workspace(workspace_id, now);
        self.workspaces[index].temporary = false;
        self.workspaces[index].updated_at_ms = now;
        self.notify_changed(StateChange::SETTINGS.union(StateChange::FEED), cx);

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
            let promoted = !temporary && self.workspaces[existing_idx].temporary;

            if promoted {
                let now = now_ms();
                self.runtime.activate_workspace(&existing_id, now);
                self.workspaces[existing_idx].temporary = false;
                self.workspaces[existing_idx].updated_at_ms = now;
            }

            let existing = self.workspaces[existing_idx].clone();
            let selection_changed = self.apply_workspace_selection(&existing.id);

            if promoted {
                self.notify_changed(StateChange::SETTINGS.union(StateChange::FEED), cx);
            } else if selection_changed {
                self.notify_changed(StateChange::FEED, cx);
            }

            return Ok(existing);
        }

        let now = now_ms();

        let (workspace, restored_from_removed) = if let Some(removed_idx) = self
            .removed_workspaces
            .iter()
            .position(|ws| normalize_workspace_path_key(&ws.root_path) == normalized_target)
        {
            let mut workspace = self.removed_workspaces.remove(removed_idx);

            if let Some(explicit_name) = raw_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                workspace.name = explicit_name.to_string();
            }

            workspace.root_path = trimmed_path;
            workspace.temporary = temporary;
            workspace.pinned = false;
            workspace.updated_at_ms = now;

            (workspace, true)
        } else {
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

            let workspace = WorkspaceConfig {
                id: WorkspaceId::from(Uuid::new_v4().to_string()),
                name: derived_name,
                root_path: trimmed_path,
                additional_dirs: Vec::new(),
                trust_policy: None,
                default_provider_id: None,
                workspace_type: WorkspaceType::Standard,
                bot_id: None,
                temporary,
                pinned: false,
                created_at_ms: now,
                updated_at_ms: now,
            };
            self.runtime.upsert_workspace(&workspace);

            (workspace, false)
        };

        self.workspaces.push(workspace.clone());
        self.active_workspace_id = Some(workspace.id.clone());
        self.active_chat_id = None;
        self.active_terminal_id = None;
        self.active_surface = ActiveSurface::Workspace;
        self.nav_history.push(self.current_nav_target());

        self.persist_desktop_ui(DesktopUiStatePatch {
            active_workspace_id: FieldPatch::Set(workspace.id.clone()),
            active_chat_id: FieldPatch::Clear,
            active_terminal_id: FieldPatch::Clear,
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(
            StateChange::SETTINGS
                .union(StateChange::CHATS_CATALOG)
                .union(StateChange::FEED),
            cx,
        );

        if restored_from_removed {
            let bridge = self.runtime.clone();
            let ws_restore = workspace.clone();
            let restore_task = gpui_tokio::Tokio::spawn(cx, async move {
                bridge.restore_workspace_and_hydrate(ws_restore).await
            });

            cx.spawn(async move |this, cx| {
                if let Ok(Ok(restored)) = restore_task.await {
                    let _ = this.update(cx, |this, cx| {
                        this.apply_restored_workspace_data(restored, cx);
                    });
                }
            })
            .detach();
        }

        Ok(workspace)
    }

    fn apply_restored_workspace_data(
        &mut self,
        restored: RestoredWorkspaceData,
        cx: &mut Context<Self>,
    ) {
        let Some(ws_root) = self
            .workspaces
            .iter()
            .find(|ws| ws.id == restored.workspace_id)
            .map(|ws| ws.root_path.clone())
        else {
            return;
        };

        let mut added_chats = false;

        if !restored.chats.is_empty() {
            let existing_chat_ids: HashSet<ChatId> =
                self.chats.iter().map(|c| c.chat_id.clone()).collect();

            for record in restored.chats {
                if !existing_chat_ids.contains(&record.chat_id) {
                    self.chats.push(ChatSummary::from(record));
                    added_chats = true;
                }
            }
        }

        let mut added_terminals = false;

        if !restored.terminals.is_empty() {
            let existing_term_ids: HashSet<TerminalId> =
                self.terminals.iter().map(|t| t.id.clone()).collect();

            for record in restored.terminals {
                if !existing_term_ids.contains(&record.id) {
                    let mut summary = TerminalSummary::from(record);
                    if !ws_root.trim().is_empty() {
                        summary.cwd = ws_root.clone();
                    }
                    self.terminals.push(summary);
                    added_terminals = true;
                }
            }
        }

        let mut added_drafts = false;

        for (chat_id, draft) in restored.drafts {
            if !draft.is_empty() && !self.drafts.contains_key(&chat_id) {
                self.drafts.insert(chat_id, draft);
                added_drafts = true;
            }
        }

        let mut added_mcp = false;

        if !restored.mcp_servers.is_empty() {
            let existing_mcp_ids: HashSet<_> =
                self.mcp_servers.iter().map(|s| s.id.clone()).collect();

            for server in restored.mcp_servers {
                if !existing_mcp_ids.contains(&server.id) {
                    self.mcp_servers.push(server);
                    added_mcp = true;
                }
            }

            if added_mcp {
                self.mcp_servers = sort_mcp_servers(&self.mcp_servers);
            }
        }

        let mut added_trusts = false;

        for trust in restored.repo_script_trusts {
            let exists = self.repo_script_trusts.iter().any(|existing| {
                existing.workspace_id == trust.workspace_id
                    && existing.target_key == trust.target_key
            });

            if !exists {
                self.repo_script_trusts.push(trust);
                added_trusts = true;
            }
        }

        if added_chats || added_terminals {
            apply_workspace_tab_order(
                &mut self.chats,
                &self.terminals,
                &self.workspaces,
                &mut self.workspace_tab_order,
            );
        }

        let mut selection_updated = false;

        if (added_chats || added_terminals)
            && self.active_workspace_id.as_ref() == Some(&restored.workspace_id)
            && self.active_chat_id.is_none()
            && self.active_terminal_id.is_none()
        {
            self.active_chat_id = self
                .chats
                .iter()
                .find(|chat| chat.workspace_id == restored.workspace_id)
                .map(|chat| chat.chat_id.clone());

            if let Some(chat_id) = &self.active_chat_id {
                if self
                    .chats
                    .iter()
                    .any(|chat| &chat.chat_id == chat_id && !chat.hibernated)
                {
                    self.background_views.touch(chat_id.clone());
                }

                selection_updated = true;
            } else {
                self.active_terminal_id = self
                    .terminals
                    .iter()
                    .find(|term| {
                        term.workspace_id == restored.workspace_id && term.is_workspace_tab()
                    })
                    .map(|term| term.id.clone());

                selection_updated = self.active_terminal_id.is_some();
            }
        }

        if selection_updated {
            self.persist_desktop_ui(DesktopUiStatePatch {
                active_chat_id: FieldPatch::from_option(self.active_chat_id.clone()),
                active_terminal_id: FieldPatch::from_option(self.active_terminal_id.clone()),
                ..DesktopUiStatePatch::default()
            });
        }

        let mut changes = StateChange::EMPTY;

        if added_mcp || added_trusts {
            changes = changes.union(StateChange::SETTINGS);
        }

        if added_chats || added_drafts || selection_updated {
            changes = changes
                .union(StateChange::CHATS_CATALOG)
                .union(StateChange::FEED);
        }

        if added_terminals {
            changes = changes.union(StateChange::TERMINALS);
        }
        if !changes.is_empty() {
            self.notify_changed(changes, cx);
        }
    }

    pub fn delete_workspace(
        &mut self,
        workspace_id: &WorkspaceId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        self.remove_workspace(workspace_id, WorkspaceRemovalMode::DeleteWithData, cx)
    }

    pub fn remove_workspace(
        &mut self,
        workspace_id: &WorkspaceId,
        mode: WorkspaceRemovalMode,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let removed_terminal_ids: Vec<TerminalId> = self
            .terminals
            .iter()
            .filter(|term| &term.workspace_id == workspace_id)
            .map(|term| term.id.clone())
            .collect();

        if let Some(registry) = self.runtime.terminal_registry() {
            for term_id in &removed_terminal_ids {
                registry.remove_and_shutdown(term_id);
            }
        }

        let deleted_chats: Vec<(ChatId, bool)> = self
            .chats
            .iter()
            .filter(|chat| &chat.workspace_id == workspace_id)
            .map(|chat| (chat.chat_id.clone(), chat.persisted))
            .collect();

        let removed_workspace = self
            .workspaces
            .iter()
            .position(|ws| &ws.id == workspace_id)
            .map(|idx| self.workspaces.remove(idx));

        match mode {
            WorkspaceRemovalMode::DeleteWithData => {
                self.removed_workspaces.retain(|ws| &ws.id != workspace_id);
                let chat_ids: Vec<ChatId> = deleted_chats
                    .iter()
                    .map(|(chat_id, _)| chat_id.clone())
                    .collect();
                self.runtime.delete_workspace(workspace_id, chat_ids, cx);
            }
            WorkspaceRemovalMode::RemoveOnly => {
                let now = now_ms();

                if let Some(mut ws) = removed_workspace {
                    ws.pinned = false;
                    ws.temporary = false;
                    ws.updated_at_ms = now;
                    self.removed_workspaces
                        .retain(|existing| existing.id != ws.id);
                    self.removed_workspaces.push(ws);
                }

                self.runtime.remove_workspace_keep_data(
                    workspace_id,
                    deleted_chats.clone(),
                    now,
                    cx,
                );
            }
        }

        self.uncollapse_workspace(workspace_id);
        self.workspace_tab_order.remove(workspace_id);
        self.mcp_servers
            .retain(|server| server.workspace_id.as_ref() != Some(workspace_id));
        self.repo_script_trusts
            .retain(|record| &record.workspace_id != workspace_id);
        self.chats.retain(|chat| &chat.workspace_id != workspace_id);
        self.terminals
            .retain(|term| &term.workspace_id != workspace_id);

        for (chat_id, persisted) in &deleted_chats {
            nmd_chat_ui::release_chat_html_previews(chat_id, cx);

            if !persisted {
                self.runtime.discard_unpersisted_chat(chat_id, cx);
            } else if mode == WorkspaceRemovalMode::DeleteWithData {
                self.runtime.cancel_pending_draft_write(chat_id);
            }

            self.drafts.remove(chat_id);
            self.cleanup_right_panel_for_chat(chat_id);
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
            active_workspace_id: FieldPatch::from_option(self.active_workspace_id.clone()),
            active_chat_id: FieldPatch::from_option(self.active_chat_id.clone()),
            active_terminal_id: FieldPatch::from_option(self.active_terminal_id.clone()),
            collapsed_workspace_ids: Some(self.collapsed_workspaces.clone()),
            workspace_tab_order: Some(self.workspace_tab_order.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(
            StateChange::SETTINGS
                .union(StateChange::CHATS_CATALOG)
                .union(StateChange::FEED),
            cx,
        );

        Ok(())
    }

    pub fn set_workspace_pinned(
        &mut self,
        workspace_id: &WorkspaceId,
        pinned: bool,
        cx: &mut Context<Self>,
    ) -> Result<bool> {
        let Some(src_idx) = self.workspaces.iter().position(|ws| &ws.id == workspace_id) else {
            return Ok(false);
        };
        if self.workspaces[src_idx].pinned == pinned {
            return Ok(false);
        }

        let now = now_ms();
        let mut workspace = self.workspaces.remove(src_idx);
        workspace.pinned = pinned;
        workspace.updated_at_ms = now;

        // Place pinned workspaces at the end of the pinned partition and unpinned
        // workspaces at the top of the unpinned partition right below pinned items.
        let insert_idx = self.workspaces.iter().take_while(|ws| ws.pinned).count();
        self.workspaces.insert(insert_idx, workspace);
        let ordered_ids: Vec<WorkspaceId> =
            self.workspaces.iter().map(|ws| ws.id.clone()).collect();
        self.runtime
            .set_workspace_pinned(workspace_id, pinned, now, &ordered_ids);
        self.notify_changed(StateChange::SETTINGS.union(StateChange::FEED), cx);

        Ok(true)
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
        if self.workspaces[src_idx].pinned != self.workspaces[dst_idx].pinned {
            return Ok(());
        }

        let moved = self.workspaces.remove(src_idx);
        self.workspaces.insert(dst_idx, moved);
        let ordered_ids: Vec<WorkspaceId> =
            self.workspaces.iter().map(|ws| ws.id.clone()).collect();
        self.runtime.reorder_workspaces(&ordered_ids);

        self.notify_changed(StateChange::SETTINGS.union(StateChange::FEED), cx);

        Ok(())
    }

    #[cfg(test)]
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

    fn apply_nav_target(&mut self, target: NavTarget, cx: &mut Context<Self>) {
        self.active_surface = target.surface;

        if let Some(ws_id) = target.workspace_id
            && self.workspace_by_id(&ws_id).is_some()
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
            active_workspace_id: FieldPatch::from_option(self.active_workspace_id.clone()),
            active_chat_id: FieldPatch::from_option(self.active_chat_id.clone()),
            active_terminal_id: FieldPatch::from_option(self.active_terminal_id.clone()),
            ..DesktopUiStatePatch::default()
        });

        self.notify_changed(StateChange::FEED.union(StateChange::LAYOUT), cx);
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
        self.runtime.patch_app_state(Some(patch), None);
    }

    fn persist_desktop_ui(&self, patch: DesktopUiStatePatch) {
        self.runtime.patch_app_state(None, Some(patch));
    }

    fn bump_revisions(&mut self, change: StateChange) {
        const ISOLATED_REVISIONS: u16 = StateChange::BOTS.0;

        if (change.0 & !ISOLATED_REVISIONS) != 0 {
            self.data_revision = self.data_revision.wrapping_add(1);
        }
        if change.contains(StateChange::SETTINGS) {
            self.settings_revision = self.settings_revision.wrapping_add(1);
        }
        if change.contains(StateChange::CHATS_CATALOG) {
            self.chats_catalog_revision = self.chats_catalog_revision.wrapping_add(1);
        }
        if change.contains(StateChange::FEED) {
            self.feed_revision = self.feed_revision.wrapping_add(1);
        }
        if change.contains(StateChange::BOTS) {
            self.bots_revision = self.bots_revision.wrapping_add(1);
        }
    }

    pub(super) fn notify_right_panel_only(&mut self, cx: &mut Context<Self>) {
        self.right_panel_revision = self.right_panel_revision.wrapping_add(1);
        if self.window_visible {
            cx.notify();
        }
    }

    fn notify_changed(&mut self, change: StateChange, cx: &mut Context<Self>) {
        self.bump_revisions(change);
        if self.window_visible {
            cx.notify();
        }
    }

    fn notify_layout_only_if_visible(&self, cx: &mut Context<Self>) {
        if self.window_visible {
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;
    use std::rc::Rc;
    use std::time::Duration;

    use gpui::{AppContext as _, TestAppContext, WindowAppearance};
    use nmd_protocol::provider::{DiscoveredProviderModel, ProviderStatus, ProviderStatusSnapshot};
    use nmd_protocol::state::FrameRateLimit;
    use tempfile::TempDir;

    use super::{
        AppState, HIDDEN_PUBLISHER_COALESCE_MS, ProviderModelNotice, effective_coalesce_ms,
        publisher_coalesce_ms_for_display,
    };
    use crate::app_runtime::AppRuntime;

    #[test]
    fn frame_rate_limit_coalesce_covers_display_rates_and_hidden_state() {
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

    #[gpui::test]
    async fn terminal_cwd_stays_in_memory_and_resets_to_workspace_root_on_hydrate(
        cx: &mut TestAppContext,
    ) {
        cx.background_executor.allow_parking();
        let temp_dir = TempDir::new().expect("temp data dir");
        let ws_root = temp_dir.path().join("workspace-root");
        let nested_dir = ws_root.join("subdir");
        fs::create_dir_all(&nested_dir).expect("create workspace dirs");
        let ws_root_str = ws_root.to_string_lossy().into_owned();
        let nested_str = nested_dir.to_string_lossy().into_owned();

        let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
        let initial_hydrated = bridge
            .rehydrate_state_for_test()
            .await
            .expect("initial hydrate");

        let store = cx.update(|cx| {
            cx.new(|cx| {
                AppState::hydrate(bridge.clone(), initial_hydrated, WindowAppearance::Dark, cx)
            })
        });

        let (workspace, term) = store.update(cx, |store, cx| {
            let ws = store
                .add_workspace(ws_root_str.clone(), Some("Repo".to_string()), cx)
                .expect("add workspace");
            let term = store
                .create_terminal_tab(Some(ws.id.clone()), None, None, cx)
                .expect("create terminal");

            (ws, term)
        });

        // Runtime OSC 7 CWD update stays in memory without queuing a DB write.
        store.update(cx, |store, cx| {
            store.update_terminal_osc_meta(&term.id, None, Some(nested_str.clone()), cx);
        });

        store.read_with(cx, |store, _| {
            assert_eq!(
                store.terminal_by_id(&term.id).map(|t| t.cwd.as_str()),
                Some(nested_str.as_str())
            );
            assert!(store.pending_terminal_meta_writes.is_empty());
        });

        // Simulate a stale/legacy URI saved in SQLite before an app restart.
        bridge.update_terminal_meta(&term.id, "shell", "file:///C:/projects/demo", "pwsh");
        let rehydrated = bridge
            .rehydrate_state_for_test()
            .await
            .expect("rehydrate shell state");
        let rehydrated_store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), rehydrated, WindowAppearance::Dark, cx))
        });

        rehydrated_store.read_with(cx, |store, _| {
            let hydrated_term = store
                .terminal_by_id(&term.id)
                .expect("rehydrated terminal exists");
            assert_eq!(hydrated_term.cwd, workspace.root_path);
        });
    }

    #[gpui::test]
    async fn reselecting_provider_preserves_dormant_chat_options(cx: &mut TestAppContext) {
        let dir = TempDir::new().unwrap();
        let bridge = AppRuntime::open_in_memory(dir.path()).unwrap();
        let initial = bridge.hydrate_initial_state().unwrap();
        let store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), initial, WindowAppearance::Dark, cx))
        });

        store.update(cx, |s, cx| {
            let ws = s
                .add_workspace(dir.path().to_string_lossy().into_owned(), None, cx)
                .unwrap();
            let chat = s.create_chat(Some(ws.id), None, None, cx).unwrap();
            let id = &chat.chat_id;

            let other = s
                .providers()
                .iter()
                .find(|p| p.id != chat.provider_id)
                .unwrap()
                .id
                .clone();

            s.chats[0].last_mode_id = Some("plan".into());
            s.chats[0].last_model_id = Some("model".into());
            s.chats[0].last_thought_level = Some("high".into());
            bridge.queue_pending_mode(id, "plan".into());

            for persisted in [false, true] {
                if persisted {
                    assert!(s.ensure_chat_persisted(id));
                }

                let before = s.chats[0].clone();
                let revisions = (s.chats_catalog_revision(), s.feed_revision());
                assert!(!s.switch_chat_provider(id, &chat.provider_id, cx).unwrap());
                assert_eq!(s.chats[0], before);
                assert_eq!((s.chats_catalog_revision(), s.feed_revision()), revisions);
                assert!(bridge.pending_chat_options(id).is_some());
            }

            assert!(s.switch_chat_provider(id, &other, cx).unwrap());
            assert_eq!(s.chats[0].provider_id, other);
            assert!(s.chats[0].last_mode_id.is_none());
            assert!(s.chats[0].last_model_id.is_none());
            assert!(s.chats[0].last_thought_level.is_none());
            assert!(bridge.pending_chat_options(id).is_none());
        });
    }

    #[gpui::test]
    async fn normalized_workspace_and_title_edits_only_publish_real_changes(
        cx: &mut TestAppContext,
    ) {
        let dir = TempDir::new().unwrap();
        let bridge = AppRuntime::open_in_memory(dir.path()).unwrap();
        let initial = bridge.hydrate_initial_state().unwrap();
        let store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), initial, WindowAppearance::Dark, cx))
        });

        store.update(cx, |s, cx| {
            let ws = s
                .add_workspace(
                    dir.path().to_string_lossy().into_owned(),
                    Some("Repo".into()),
                    cx,
                )
                .unwrap();

            let chat = s
                .create_chat(Some(ws.id.clone()), None, Some("Auto title".into()), cx)
                .unwrap();
            let term = s
                .create_terminal_tab(Some(ws.id.clone()), None, None, cx)
                .unwrap();

            let revisions = |s: &AppState| {
                (
                    s.data_revision(),
                    s.settings_revision(),
                    s.chats_catalog_revision(),
                    s.feed_revision(),
                )
            };
            let before = revisions(s);

            let mut same = ws.clone();
            same.name = " Repo ".into();
            same.updated_at_ms = 0;
            same.additional_dirs = vec![ws.root_path.clone(), " ".into()];

            assert_eq!(s.update_workspace(same, cx).unwrap(), ws);

            s.rename_chat(&chat.chat_id, None, cx).unwrap();
            s.rename_terminal(&term.id, Some(" "), cx).unwrap();
            assert_eq!(revisions(s), before);

            // An explicit title matching the automatic title still pins it.
            s.rename_chat(&chat.chat_id, Some("Auto title"), cx)
                .unwrap();
            let record = s.chats[0].to_local_chat_record();
            assert_eq!(record.custom_title.as_deref(), Some("Auto title"));
            assert!(super::ChatSummary::from(record).has_custom_title);
            s.rename_terminal(&term.id, Some("Console"), cx).unwrap();
            let pinned = revisions(s);
            assert_ne!(pinned, before);

            s.rename_chat(&chat.chat_id, Some(" Auto\n title "), cx)
                .unwrap();
            s.rename_terminal(&term.id, Some(" Console "), cx).unwrap();
            assert_eq!(revisions(s), pinned);
            s.rename_chat(&chat.chat_id, None, cx).unwrap();
            s.rename_terminal(&term.id, None, cx).unwrap();
            assert!(!s.chats[0].has_custom_title);
            assert_eq!(s.chats[0].title, "Auto title");
            assert!(s.terminals[0].custom_title.is_none());
            assert_ne!(revisions(s), pinned);
        });
    }

    #[gpui::test]
    async fn quota_updates_advance_only_quota_revision_and_deduplicate(cx: &mut TestAppContext) {
        use nmd_base::id::ProviderId;
        use nmd_protocol::provider::ProviderType;
        use nmd_protocol::quota::{
            ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus, QuotaDisplayMode,
            QuotaWindow, QuotaWindowType,
        };

        let temp_dir = TempDir::new().expect("create temp dir");
        let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
        let hydrated = bridge
            .hydrate_initial_state()
            .expect("hydrate initial state");
        let store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, WindowAppearance::Dark, cx))
        });

        let app_notifies = Rc::new(Cell::new(0usize));
        let app_counter = Rc::clone(&app_notifies);

        let _app_sub = cx.update(|cx| {
            cx.observe(&store, move |_, _| {
                app_counter.set(app_counter.get() + 1);
            })
        });

        let quota_store = store.read_with(cx, |s, _| s.quota_store().clone());

        let (base_data, base_settings, base_catalog, base_feed, base_quota) =
            store.read_with(cx, |s, app| {
                (
                    s.data_revision(),
                    s.settings_revision(),
                    s.chats_catalog_revision(),
                    s.feed_revision(),
                    s.quota_store().read(app).revision(),
                )
            });

        let snap = ProviderQuotaSnapshot {
            provider_id: ProviderId::from("claude-code"),
            provider_type: ProviderType::Claude,
            status: ProviderQuotaStatus::Ok,
            source: Some(ProviderQuotaSource::Sdk),
            plan_type: Some("max".to_string()),
            email: None,
            windows: vec![QuotaWindow {
                id: "five_hour".to_string(),
                window_type: QuotaWindowType::Session,
                label: "Session".to_string(),
                group: None,
                group_description: None,
                used_percent: 40.0,
                resets_at_ms: None,
                window_duration_mins: Some(300),
            }],
            extra_usage: None,
            checked_at_ms: 1_750_000_000_000,
            updated_at_ms: Some(1_750_000_000_000),
            unavailable_reason: None,
            error: None,
            retry_at_ms: None,
        };

        quota_store.update(cx, |q, cx| {
            q.apply_quotas(vec![snap.clone()], cx);
        });

        let rev_after_first = store.read_with(cx, |s, app| {
            assert_eq!(s.data_revision(), base_data);
            assert_eq!(s.settings_revision(), base_settings);
            assert_eq!(s.chats_catalog_revision(), base_catalog);
            assert_eq!(s.feed_revision(), base_feed);
            assert_eq!(s.quota_store().read(app).revision(), base_quota + 1);
            s.quota_store().read(app).revision()
        });

        assert_eq!(
            app_notifies.get(),
            0,
            "quota update must not notify AppState"
        );

        // Applying an identical snapshot is a strict no-op (zero redraw).
        quota_store.update(cx, |q, cx| {
            q.apply_quotas(vec![snap], cx);
        });
        store.read_with(cx, |s, app| {
            assert_eq!(s.quota_store().read(app).revision(), rev_after_first);
            assert_eq!(s.data_revision(), base_data);
        });

        // Toggling quota display mode also isolates redraws to QuotaStore.
        store.update(cx, |s, cx| {
            s.set_quota_display_mode(QuotaDisplayMode::Used, cx);
        });

        store.read_with(cx, |s, app| {
            let quota = s.quota_store().read(app);
            assert_eq!(quota.display_mode(), QuotaDisplayMode::Used);
            assert_eq!(quota.revision(), rev_after_first + 1);
            assert_eq!(s.data_revision(), base_data);
            assert_eq!(s.settings_revision(), base_settings);
        });

        assert_eq!(
            app_notifies.get(),
            0,
            "quota display mode toggle must not notify AppState"
        );
    }

    #[gpui::test]
    async fn saving_custom_endpoint_clears_provider_subscription_quota(cx: &mut TestAppContext) {
        use nmd_protocol::provider::ProviderType;
        use nmd_protocol::quota::{
            ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus, QuotaWindow,
            QuotaWindowType,
        };
        use nmd_storage::provider::ProviderApiConfig;

        cx.background_executor.allow_parking();
        cx.update(gpui_tokio::init);
        let temp_dir = TempDir::new().expect("create temp dir");
        let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
        let hydrated = bridge
            .hydrate_initial_state()
            .expect("hydrate initial state");
        let store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, WindowAppearance::Dark, cx))
        });

        let mut claude = store.read_with(cx, |s, _| {
            s.providers()
                .iter()
                .find(|p| p.ty() == ProviderType::Claude)
                .cloned()
                .expect("claude builtin provider")
        });
        let claude_id = claude.id.clone();

        let snap = ProviderQuotaSnapshot {
            provider_id: claude_id.clone(),
            provider_type: ProviderType::Claude,
            status: ProviderQuotaStatus::Ok,
            source: Some(ProviderQuotaSource::Sdk),
            plan_type: Some("max".to_string()),
            email: None,
            windows: vec![QuotaWindow {
                id: "five_hour".to_string(),
                window_type: QuotaWindowType::Session,
                label: "Session".to_string(),
                group: None,
                group_description: None,
                used_percent: 35.0,
                resets_at_ms: None,
                window_duration_mins: Some(300),
            }],
            extra_usage: None,
            checked_at_ms: 1_750_000_000_000,
            updated_at_ms: Some(1_750_000_000_000),
            unavailable_reason: None,
            error: None,
            retry_at_ms: None,
        };

        let quota_store = store.read_with(cx, |s, _| s.quota_store().clone());
        quota_store.update(cx, |q, cx| {
            q.apply_quotas(vec![snap], cx);
        });
        store.read_with(cx, |s, app| {
            assert!(s.quota_store().read(app).quotas().contains_key(&claude_id));
        });

        claude
            .options
            .set_custom_api(Some(ProviderApiConfig::with_plaintext_key(
                "https://proxy.example.com",
                "sk-custom",
            )));

        let save_task = store.update(cx, |s, cx| s.save_provider(claude, cx));
        save_task.await.expect("save provider with custom endpoint");
        store.read_with(cx, |s, app| {
            assert!(!s.quota_store().read(app).quotas().contains_key(&claude_id));
        });

        // Refreshing a custom-endpoint provider is a strict no-op (zero speculative redraws).
        let quota_rev_before = quota_store.read_with(cx, |q, _| q.revision());
        store.update(cx, |s, cx| {
            s.refresh_provider_quotas(Some(claude_id.clone()), true, cx);
        });

        store.read_with(cx, |s, app| {
            let quota = s.quota_store().read(app);
            assert_eq!(quota.revision(), quota_rev_before);
            assert!(!quota.is_refreshing_all(s.providers()));
        });
    }

    #[gpui::test]
    async fn token_usage_updates_advance_only_token_usage_revision_and_deduplicate(
        cx: &mut TestAppContext,
    ) {
        use nmd_protocol::token_usage::{TokenUsageSnapshot, TokenUsageStatus, TokenUsageTotals};

        let temp_dir = TempDir::new().expect("create temp dir");
        let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
        let hydrated = bridge
            .hydrate_initial_state()
            .expect("hydrate initial state");
        let store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, WindowAppearance::Dark, cx))
        });

        let app_notifies = Rc::new(Cell::new(0usize));
        let app_counter = Rc::clone(&app_notifies);

        let _app_sub = cx.update(|cx| {
            cx.observe(&store, move |_, _| {
                app_counter.set(app_counter.get() + 1);
            })
        });

        let token_usage_store = store.read_with(cx, |s, _| s.token_usage_store().clone());

        let (base_data, base_settings, base_catalog, base_feed, base_quota, base_token) = store
            .read_with(cx, |s, app| {
                (
                    s.data_revision(),
                    s.settings_revision(),
                    s.chats_catalog_revision(),
                    s.feed_revision(),
                    s.quota_store().read(app).revision(),
                    s.token_usage_store().read(app).revision(),
                )
            });

        let mut snap = TokenUsageSnapshot::idle(42, "Asia/Shanghai".into(), "2026-11-04".into());
        snap.status = TokenUsageStatus::Ok;
        snap.checked_at_ms = 1_765_800_000_000;
        snap.updated_at_ms = Some(1_765_800_000_000);
        snap.totals = TokenUsageTotals {
            total_tokens: 42_000,
            ..TokenUsageTotals::default()
        };
        token_usage_store.update(cx, |u, cx| {
            u.apply_snapshot(snap.clone(), cx);
        });

        let rev_after_first = store.read_with(cx, |s, app| {
            let usage = s.token_usage_store().read(app);
            assert_eq!(s.data_revision(), base_data);
            assert_eq!(s.settings_revision(), base_settings);
            assert_eq!(s.chats_catalog_revision(), base_catalog);
            assert_eq!(s.feed_revision(), base_feed);
            assert_eq!(s.quota_store().read(app).revision(), base_quota);
            assert_eq!(usage.revision(), base_token + 1);
            assert_eq!(usage.snapshot().totals.total_tokens, 42_000);

            usage.revision()
        });

        assert_eq!(
            app_notifies.get(),
            0,
            "token usage update must not notify AppState"
        );

        // Applying an identical snapshot is a strict no-op (zero redraw).
        token_usage_store.update(cx, |u, cx| {
            u.apply_snapshot(snap, cx);
        });
        store.read_with(cx, |s, app| {
            assert_eq!(s.token_usage_store().read(app).revision(), rev_after_first);
            assert_eq!(s.data_revision(), base_data);
        });
    }

    #[gpui::test]
    async fn right_panel_isolates_revisions_and_supports_hide_reopen_delete_promote(
        cx: &mut TestAppContext,
    ) {
        use nmd_base::id::TranscriptItemId;
        use nmd_protocol::chat::{ChatPhase, TranscriptItem, UserMessageItem};

        use super::AuxTabId;

        cx.background_executor.allow_parking();
        cx.update(gpui_tokio::init);

        let temp_dir = TempDir::new().expect("create temp dir");
        let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
        let hydrated = bridge
            .hydrate_initial_state()
            .expect("hydrate initial state");
        let store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, WindowAppearance::Dark, cx))
        });
        let workspace_path = temp_dir.path().to_string_lossy().to_string();
        let ws = store
            .update(cx, |s, cx| s.add_workspace(workspace_path, None, cx))
            .expect("add workspace");

        let main_chat = store
            .update(cx, |s, cx| {
                let chat = s.create_chat(Some(ws.id), None, None, cx)?;
                s.ensure_chat_persisted(&chat.chat_id);
                Ok::<_, anyhow::Error>(chat)
            })
            .expect("create main chat");

        bridge
            .seed_transcript_for_test(
                &main_chat.chat_id,
                vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
                    id: TranscriptItemId::from("u1"),
                    turn: 1,
                    text: "Explain the right sidebar architecture".to_string(),
                    attachments: Vec::new(),
                    references: None,
                    created_at_ms: 1_000,
                }))],
            )
            .await
            .expect("seed transcript");

        let (
            base_data,
            base_settings,
            base_catalog,
            base_feed,
            base_right_rev,
            base_right_width_rev,
        ) = store.read_with(cx, |s, _| {
            (
                s.data_revision(),
                s.settings_revision(),
                s.chats_catalog_revision(),
                s.feed_revision(),
                s.right_panel_revision(),
                s.right_panel_width_revision(),
            )
        });

        // Opening the right panel advances only right_panel_revision.
        store.update(cx, |s, cx| {
            s.toggle_right_panel(&main_chat.chat_id, cx);
        });

        let rev_after_open = store.read_with(cx, |s, _| {
            assert!(s.is_right_panel_open(&main_chat.chat_id));
            assert_eq!(s.data_revision(), base_data);
            assert_eq!(s.settings_revision(), base_settings);
            assert_eq!(s.chats_catalog_revision(), base_catalog);
            assert_eq!(s.feed_revision(), base_feed);
            assert_eq!(s.right_panel_revision(), base_right_rev + 1);

            s.right_panel_revision()
        });

        // Creating two side chats opens multi-tab strip without touching main chat catalog.
        let s1 = store
            .update(cx, |s, cx| s.create_side_chat(&main_chat.chat_id, None, cx))
            .await
            .expect("create side chat 1");

        let s2 = store
            .update(cx, |s, cx| {
                s.create_side_chat(&main_chat.chat_id, Some("Second side".to_string()), cx)
            })
            .await
            .expect("create side chat 2");

        store.read_with(cx, |s, _| {
            assert_eq!(s.chats().len(), 1);
            assert_eq!(s.data_revision(), base_data);
            assert_eq!(s.chats_catalog_revision(), base_catalog);
            assert!(s.right_panel_revision() > rev_after_open);
            let panel = s.right_panel_state(&main_chat.chat_id);
            assert_eq!(panel.open_tabs.len(), 2);
            assert_eq!(panel.side_chats.len(), 2);
            assert_eq!(
                panel.active_tab,
                Some(AuxTabId::SideChat(s2.chat_id.clone()))
            );
        });

        // Ratio drags advance only right_panel_width_revision and deduplicate identical values.
        store.update(cx, |s, cx| {
            s.set_right_panel_ratio_live(0.68, cx);
        });

        let width_rev_after_drag = store.read_with(cx, |s, _| {
            assert_eq!(s.data_revision(), base_data);
            assert_eq!(s.right_panel_width_revision(), base_right_width_rev + 1);
            assert!((s.right_panel_sizing().ratio().expect("ratio sizing") - 0.68).abs() < 0.001);
            s.right_panel_width_revision()
        });

        store.update(cx, |s, cx| {
            s.set_right_panel_ratio_live(0.68, cx);
        });
        store.read_with(cx, |s, _| {
            assert_eq!(s.right_panel_width_revision(), width_rev_after_drag);
        });

        // Maximizing/restoring isolates to right_panel_revision and resets when closing the panel.
        let rev_before_max = store.read_with(cx, |s, _| s.right_panel_revision());
        store.update(cx, |s, cx| {
            s.toggle_right_panel_maximized(&main_chat.chat_id, cx);
        });

        store.read_with(cx, |s, _| {
            assert!(s.is_right_panel_maximized(&main_chat.chat_id));
            assert_eq!(s.data_revision(), base_data);
            assert_eq!(s.settings_revision(), base_settings);
            assert_eq!(s.chats_catalog_revision(), base_catalog);
            assert_eq!(s.feed_revision(), base_feed);
            assert_eq!(s.right_panel_revision(), rev_before_max + 1);
        });

        store.update(cx, |s, cx| {
            s.set_right_panel_open(&main_chat.chat_id, false, cx);
        });
        store.read_with(cx, |s, _| {
            assert!(!s.is_right_panel_open(&main_chat.chat_id));
            assert!(!s.is_right_panel_maximized(&main_chat.chat_id));
        });

        // Maximizing while closed opens and maximizes in one mutation, then restores cleanly.
        store.update(cx, |s, cx| {
            s.set_right_panel_maximized(&main_chat.chat_id, true, cx);
        });
        store.read_with(cx, |s, _| {
            assert!(s.is_right_panel_open(&main_chat.chat_id));
            assert!(s.is_right_panel_maximized(&main_chat.chat_id));
        });

        store.update(cx, |s, cx| {
            s.toggle_right_panel_maximized(&main_chat.chat_id, cx);
        });
        store.read_with(cx, |s, _| {
            assert!(s.is_right_panel_open(&main_chat.chat_id));
            assert!(!s.is_right_panel_maximized(&main_chat.chat_id));
        });

        // Runtime status updates deduplicate identical values and stay off data_revision.
        store.update(cx, |s, cx| {
            s.update_side_chat_runtime_state(
                &main_chat.chat_id,
                &s1.chat_id,
                Some(ChatPhase::Prompting),
                Some("First question".to_string()),
                Some(2_000),
                cx,
            );
        });

        let rev_after_status = store.read_with(cx, |s, _| {
            assert_eq!(s.data_revision(), base_data);
            let panel = s.right_panel_state(&main_chat.chat_id);
            let entry = panel.side_chat(&s1.chat_id).expect("s1 exists");
            assert_eq!(entry.phase, ChatPhase::Prompting);
            assert_eq!(entry.title, "First question");
            s.right_panel_revision()
        });

        store.update(cx, |s, cx| {
            s.update_side_chat_runtime_state(
                &main_chat.chat_id,
                &s1.chat_id,
                Some(ChatPhase::Prompting),
                Some("First question".to_string()),
                Some(2_000),
                cx,
            );
        });

        store.read_with(cx, |s, _| {
            assert_eq!(s.right_panel_revision(), rev_after_status);
        });

        // Closing a tab only hides it; the persisted side chat stays reopenable.
        store.update(cx, |s, cx| {
            s.close_right_panel_tab(
                &main_chat.chat_id,
                &AuxTabId::SideChat(s1.chat_id.clone()),
                cx,
            );
        });

        store.read_with(cx, |s, _| {
            let panel = s.right_panel_state(&main_chat.chat_id);
            assert_eq!(panel.open_tabs.len(), 1);
            assert_eq!(panel.side_chats.len(), 2);
            assert_eq!(panel.hidden_side_chats().len(), 1);
            assert_eq!(panel.hidden_side_chats()[0].chat_id, s1.chat_id);
        });

        // Reopening restores the hidden tab and activates it.
        store.update(cx, |s, cx| {
            s.open_side_chat_tab(&main_chat.chat_id, &s1.chat_id, cx);
        });

        store.read_with(cx, |s, _| {
            let panel = s.right_panel_state(&main_chat.chat_id);
            assert_eq!(panel.open_tabs.len(), 2);
            assert_eq!(panel.hidden_side_chats().len(), 0);
            assert_eq!(
                panel.active_tab,
                Some(AuxTabId::SideChat(s1.chat_id.clone()))
            );
        });

        // Explicit deletion removes the side chat from both open_tabs and side_chats.
        store.update(cx, |s, cx| {
            s.delete_side_chat(&main_chat.chat_id, &s1.chat_id, cx);
        });

        store.read_with(cx, |s, _| {
            let panel = s.right_panel_state(&main_chat.chat_id);
            assert_eq!(panel.open_tabs.len(), 1);
            assert_eq!(panel.side_chats.len(), 1);
            assert!(panel.side_chat(&s1.chat_id).is_none());
            assert_eq!(
                panel.active_tab,
                Some(AuxTabId::SideChat(s2.chat_id.clone()))
            );
        });

        // Promoting s2 moves it into main chats and activates it.
        let promoted = store
            .update(cx, |s, cx| {
                s.promote_side_chat(&main_chat.chat_id, &s2.chat_id, cx)
            })
            .await
            .expect("promote side chat");
        assert_eq!(promoted.chat_id, s2.chat_id);
        assert_eq!(promoted.parent_chat_id.as_ref(), Some(&main_chat.chat_id));

        store.read_with(cx, |s, _| {
            assert_eq!(s.chats().len(), 2);
            assert_eq!(s.active_chat_id(), Some(&s2.chat_id));
            let panel = s.right_panel_state(&main_chat.chat_id);
            assert!(panel.open_tabs.is_empty());
            assert!(panel.side_chats.is_empty());
        });
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    #[gpui::test]
    async fn startup_lightweight_font_probe_resolves_defaults_without_full_catalog_scan(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            nmd_ui::init(cx, WindowAppearance::Light);
            super::probe_platform_default_fonts_async(cx);
        });
        cx.run_until_parked();

        cx.read(|cx| {
            let defaults = cx
                .try_global::<super::PlatformFontDefaults>()
                .expect("PlatformFontDefaults global should exist");

            assert!(defaults.resolved, "lightweight font probe should complete");
            assert!(
                super::DEFAULT_UI_FONT_CANDIDATES
                    .contains(&defaults.default_ui_font_family.as_ref()),
                "resolved UI font should be one of the platform candidates"
            );
            assert!(
                super::DEFAULT_MONO_FONT_CANDIDATES
                    .contains(&defaults.default_mono_font_family.as_ref()),
                "resolved mono font should be one of the platform candidates"
            );
            #[cfg(target_os = "windows")]
            assert!(
                defaults.windows_caption_font.is_some(),
                "Windows caption glyph font should be detected via DirectWrite"
            );

            // Full system font catalog scan must remain lazy and untouched at startup.
            let (catalog, loading) = super::system_font_catalog_snapshot(cx);
            assert!(catalog.is_none() && !loading);
        });
    }

    #[gpui::test]
    async fn provider_status_probes_isolate_revisions_and_skip_empty_or_unchanged_updates(
        cx: &mut TestAppContext,
    ) {
        let dir = TempDir::new().unwrap();
        let bridge = AppRuntime::open_in_memory(dir.path()).unwrap();
        let hydrated = bridge.hydrate_initial_state().unwrap();
        let store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, WindowAppearance::Dark, cx))
        });
        let notify_count = Rc::new(Cell::new(0usize));
        let notify_counter = Rc::clone(&notify_count);

        let _sub = cx.update(|cx| {
            cx.observe(&store, move |_, _| {
                notify_counter.set(notify_counter.get() + 1);
            })
        });

        let provider_id = store.read_with(cx, |s, _| s.providers()[0].id.clone());

        let base_revs = store.read_with(cx, |s, app| {
            (
                s.data_revision(),
                s.settings_revision(),
                s.providers_revision(),
                s.provider_health_store().read(app).status_revision(),
            )
        });

        // Empty status batch does nothing and emits zero notifications.
        store.update(cx, |s, cx| {
            s.apply_provider_statuses(Vec::new(), cx);
        });
        assert_eq!(notify_count.get(), 0);

        let model = DiscoveredProviderModel {
            slug: "model-a".to_string(),
            name: "Model A".to_string(),
            description: None,
            is_default: Some(true),
            options: None,
        };

        let first_snap = ProviderStatusSnapshot {
            provider_id: provider_id.clone(),
            installed: true,
            status: ProviderStatus::Ready,
            version: Some("1.0.0".to_string()),
            resolved_path: Some("/bin/cli".to_string()),
            error: None,
            checked_at_ms: 1000,
            discovered_models: Some(vec![model.clone()]),
        };

        // First probe with new models advances both SETTINGS/providers_revision and status revision.
        store.update(cx, |s, cx| {
            s.apply_provider_status(first_snap.clone(), cx);
        });

        let after_first = store.read_with(cx, |s, app| {
            (
                s.data_revision(),
                s.settings_revision(),
                s.providers_revision(),
                s.provider_health_store().read(app).status_revision(),
            )
        });
        assert_eq!(after_first.0, base_revs.0 + 1);
        assert_eq!(after_first.1, base_revs.1 + 1);
        assert_eq!(after_first.2, base_revs.2 + 1);
        assert_eq!(after_first.3, base_revs.3 + 1);

        // Identical snapshot produces zero notifications and zero revision bumps.
        let count_before_dup = notify_count.get();
        store.update(cx, |s, cx| {
            s.apply_provider_status(first_snap.clone(), cx);
        });
        assert_eq!(notify_count.get(), count_before_dup);

        // Routine re-probe with unchanged models and newer checked_at_ms bumps only ProviderHealthStore.
        let routine_reprobe = ProviderStatusSnapshot {
            checked_at_ms: 2000,
            ..first_snap
        };
        store.update(cx, |s, cx| {
            s.apply_provider_statuses(vec![routine_reprobe], cx);
        });

        let after_reprobe = store.read_with(cx, |s, app| {
            (
                s.data_revision(),
                s.settings_revision(),
                s.providers_revision(),
                s.provider_health_store().read(app).status_revision(),
            )
        });

        assert_eq!(after_reprobe.0, after_first.0);
        assert_eq!(after_reprobe.1, after_first.1);
        assert_eq!(after_reprobe.2, after_first.2);
        assert_eq!(after_reprobe.3, after_first.3 + 1);
        assert_eq!(
            notify_count.get(),
            count_before_dup,
            "status-only reprobe must not notify AppState"
        );
    }

    #[gpui::test]
    async fn provider_models_refreshing_is_isolated_from_data_and_settings_revisions(
        cx: &mut TestAppContext,
    ) {
        let dir = TempDir::new().unwrap();
        let bridge = AppRuntime::open_in_memory(dir.path()).unwrap();
        let hydrated = bridge.hydrate_initial_state().unwrap();
        let store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, WindowAppearance::Dark, cx))
        });
        let provider_id = store.read_with(cx, |s, _| s.providers()[0].id.clone());

        let snapshot_revs = |s: &AppState, app: &gpui::App| {
            let health = s.provider_health_store().read(app);

            (
                s.data_revision(),
                s.settings_revision(),
                s.providers_revision(),
                health.refreshing_revision(),
                health.notices_revision(),
            )
        };
        let base = store.read_with(cx, snapshot_revs);

        // Toggling refreshing state advances only provider_models_refreshing_revision.
        store.update(cx, |s, cx| {
            s.set_provider_models_refreshing(provider_id.clone(), true, cx);
        });
        let after_start = store.read_with(cx, snapshot_revs);
        assert_eq!(after_start.0, base.0);
        assert_eq!(after_start.1, base.1);
        assert_eq!(after_start.2, base.2);
        assert_eq!(after_start.3, base.3 + 1);
        assert_eq!(after_start.4, base.4);

        // Completing a refresh with no model changes keeps data/settings/providers unchanged.
        store.update(cx, |s, cx| {
            s.complete_provider_models_refresh(
                provider_id.clone(),
                None,
                Some(ProviderModelNotice::FetchError("network error".to_string())),
                cx,
            );
        });

        let after_empty_finish = store.read_with(cx, snapshot_revs);
        assert_eq!(after_empty_finish.0, after_start.0);
        assert_eq!(after_empty_finish.1, after_start.1);
        assert_eq!(after_empty_finish.2, after_start.2);
        assert_eq!(after_empty_finish.3, after_start.3 + 1);
        assert_eq!(after_empty_finish.4, after_start.4 + 1);

        // Completing a refresh with new models advances data, settings, and providers revisions.
        let model = DiscoveredProviderModel {
            slug: "model-next".to_string(),
            name: "Model Next".to_string(),
            description: None,
            is_default: Some(true),
            options: None,
        };

        store.update(cx, |s, cx| {
            s.set_provider_models_refreshing(provider_id.clone(), true, cx);
        });
        let before_models = store.read_with(cx, snapshot_revs);
        store.update(cx, |s, cx| {
            s.complete_provider_models_refresh(provider_id.clone(), Some(vec![model]), None, cx);
        });

        let after_models = store.read_with(cx, snapshot_revs);
        assert_eq!(after_models.0, before_models.0 + 1);
        assert_eq!(after_models.1, before_models.1 + 1);
        assert_eq!(after_models.2, before_models.2 + 1);
        assert_eq!(after_models.3, before_models.3 + 1);
        assert_eq!(after_models.4, before_models.4 + 1);
    }

    #[gpui::test]
    async fn repo_script_trust_refresh_and_revoke_skip_unchanged_notifications(
        cx: &mut TestAppContext,
    ) {
        cx.background_executor.allow_parking();

        let dir = TempDir::new().unwrap();
        let bridge = AppRuntime::open_in_memory(dir.path()).unwrap();
        let hydrated = bridge.hydrate_initial_state().unwrap();
        let store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, WindowAppearance::Dark, cx))
        });
        let ws = store.update(cx, |s, cx| {
            s.add_workspace(dir.path().to_string_lossy().into_owned(), None, cx)
                .unwrap()
        });
        let notify_count = Rc::new(Cell::new(0usize));
        let notify_counter = Rc::clone(&notify_count);

        let _sub = cx.update(|cx| {
            cx.observe(&store, move |_, _| {
                notify_counter.set(notify_counter.get() + 1);
            })
        });

        let base_settings_rev = store.read_with(cx, |s, _| s.settings_revision());

        // Refreshing when SQLite trusts match memory emits no notification.
        store.update(cx, |s, cx| {
            s.refresh_repo_script_trusts(cx);
        });
        let _ = bridge.list_repo_script_trusts().await.unwrap();
        cx.run_until_parked();
        assert_eq!(notify_count.get(), 0);
        assert_eq!(
            store.read_with(cx, |s, _| s.settings_revision()),
            base_settings_rev
        );

        // Revoking an untrusted workspace returns false and emits no notification.
        let revoked = store.update(cx, |s, cx| s.revoke_workspace_trust(&ws.id, cx).unwrap());
        assert!(!revoked);
        assert_eq!(notify_count.get(), 0);
        assert_eq!(
            store.read_with(cx, |s, _| s.settings_revision()),
            base_settings_rev
        );
    }

    #[gpui::test]
    async fn select_workspace_skips_redundant_notify_and_temporary_promotion_still_notifies(
        cx: &mut TestAppContext,
    ) {
        let dir = TempDir::new().unwrap();
        let bridge = AppRuntime::open_in_memory(dir.path()).unwrap();
        let hydrated = bridge.hydrate_initial_state().unwrap();
        let store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, WindowAppearance::Dark, cx))
        });
        let ws_path = dir.path().to_string_lossy().into_owned();
        let temp_ws = store.update(cx, |s, cx| {
            s.add_workspace_with_mode(ws_path.clone(), None, true, cx)
                .unwrap()
        });

        let notify_count = Rc::new(Cell::new(0usize));
        let notify_counter = Rc::clone(&notify_count);

        let _sub = cx.update(|cx| {
            cx.observe(&store, move |_, _| {
                notify_counter.set(notify_counter.get() + 1);
            })
        });

        let base_revs = store.read_with(cx, |s, _| {
            (s.data_revision(), s.settings_revision(), s.feed_revision())
        });

        // Re-selecting the already active workspace and first tab emits no notification.
        store.update(cx, |s, cx| {
            s.select_workspace(&temp_ws.id, cx);
        });
        assert_eq!(notify_count.get(), 0);
        assert_eq!(
            store.read_with(cx, |s, _| (
                s.data_revision(),
                s.settings_revision(),
                s.feed_revision()
            )),
            base_revs
        );

        // Promoting the already selected temporary workspace via add_workspace still notifies.
        let promoted = store.update(cx, |s, cx| {
            s.add_workspace(ws_path.clone(), None, cx).unwrap()
        });
        assert!(!promoted.temporary);
        assert_eq!(notify_count.get(), 1);
        let after_promote = store.read_with(cx, |s, _| {
            (s.data_revision(), s.settings_revision(), s.feed_revision())
        });
        assert_eq!(after_promote.0, base_revs.0 + 1);
        assert_eq!(after_promote.1, base_revs.1 + 1);
        assert_eq!(after_promote.2, base_revs.2 + 1);

        // Re-adding an already permanent active workspace emits no notification.
        store.update(cx, |s, cx| {
            s.add_workspace(ws_path, None, cx).unwrap();
        });
        assert_eq!(notify_count.get(), 1);
    }

    #[gpui::test]
    async fn bot_snapshots_are_isolated_from_shell_revisions_and_deduplicate_noop_updates(
        cx: &mut TestAppContext,
    ) {
        use std::sync::Arc;

        use nmd_base::id::{BotAutomationId, BotId, BotItemId, ChatId, ProviderId, WorkspaceId};
        use nmd_protocol::bot::{
            BotAutomationRecord, BotAutomationSchedule, BotAutomationTargetMode,
            BotAutomationsSnapshot, BotCatalogSnapshot, BotItemRecord, BotItemStatus,
            BotItemsSnapshot, BotRecord, BotSessionMeta, BotSessionMode, BotSummary,
        };
        use nmd_protocol::chat::ChatBackendMeta;
        use nmd_protocol::provider::ProviderType;
        use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
        use nmd_storage::records::{ChatRecord, WorkspaceConfig};
        use serde_json::json;

        use super::AuxTabId;

        cx.background_executor.allow_parking();
        cx.update(gpui_tokio::init);
        let dir = TempDir::new().unwrap();
        let bridge = AppRuntime::open_in_memory(dir.path()).unwrap();
        let hydrated = bridge.hydrate_initial_state().unwrap();
        let store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, WindowAppearance::Dark, cx))
        });
        let bot_id = BotId::from("bot-iso-1");
        let bot_ws_id = WorkspaceId::from("ws-bot-iso-1");

        let bot_home_ws = WorkspaceConfig {
            id: bot_ws_id.clone(),
            name: "Research Bot".to_string(),
            root_path: dir
                .path()
                .join("bots/research")
                .to_string_lossy()
                .into_owned(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: None,
            workspace_type: WorkspaceType::BotHome,
            bot_id: Some(bot_id.clone()),
            temporary: false,
            pinned: false,
            created_at_ms: 100,
            updated_at_ms: 100,
        };

        store.update(cx, |s, cx| {
            s.upsert_bot_home_workspace(bot_home_ws, cx);
        });
        let notify_count = Rc::new(Cell::new(0usize));
        let notify_counter = Rc::clone(&notify_count);

        let _sub = cx.update(|cx| {
            cx.observe(&store, move |_, _| {
                notify_counter.set(notify_counter.get() + 1);
            })
        });

        let items_notifies = Rc::new(Cell::new(0usize));
        let items_counter = Rc::clone(&items_notifies);
        let auto_notifies = Rc::new(Cell::new(0usize));
        let auto_counter = Rc::clone(&auto_notifies);

        let (items_store, auto_store) = store.read_with(cx, |s, _| {
            (
                s.bot_items_store().clone(),
                s.bot_automations_store().clone(),
            )
        });

        let _items_sub = cx.update(|cx| {
            cx.observe(&items_store, move |_, _| {
                items_counter.set(items_counter.get() + 1);
            })
        });

        let _auto_sub = cx.update(|cx| {
            cx.observe(&auto_store, move |_, _| {
                auto_counter.set(auto_counter.get() + 1);
            })
        });

        let base = store.read_with(cx, |s, app| {
            (
                s.data_revision(),
                s.settings_revision(),
                s.chats_catalog_revision(),
                s.feed_revision(),
                s.bots_revision(),
                s.bot_items_store().read(app).revision(),
                s.bot_automations_store().read(app).revision(),
                s.right_panel_revision(),
            )
        });

        let catalog = Arc::new(BotCatalogSnapshot {
            bots: vec![BotSummary {
                bot: BotRecord {
                    id: bot_id.clone(),
                    name: "Research Bot".to_string(),
                    slug: "research-bot".to_string(),
                    workspace_id: bot_ws_id.clone(),
                    provider_id: ProviderId::from("claude"),
                    model_override: None,
                    thought_level_override: None,
                    permission_mode: None,
                    avatar_emoji: Some("🤖".to_string()),
                    avatar_color: None,
                    home_chat_id: None,
                    first_run: false,
                    paused: false,
                    sort_order: 0,
                    config: json!({}),
                    created_at_ms: 100,
                    updated_at_ms: 100,
                },
                specialty_preview: Some("Deep research".to_string()),
                needs_you_count: 1,
                active_run_count: 0,
            }],
        });
        store.update(cx, |s, cx| s.apply_bot_catalog(Arc::clone(&catalog), cx));
        // Identical catalog must be a no-op with zero revision bump and zero notify.
        store.update(cx, |s, cx| s.apply_bot_catalog(Arc::clone(&catalog), cx));

        let items = Arc::new(BotItemsSnapshot {
            items: vec![BotItemRecord {
                id: BotItemId::from("item-1"),
                bot_id: bot_id.clone(),
                number: 1,
                origin_chat_id: None,
                title: "Confirm deployment target".to_string(),
                description: String::new(),
                done_means: String::new(),
                status: BotItemStatus::NeedsYou,
                wait_note: None,
                question: None,
                links: Vec::new(),
                version: 1,
                last_activity_at_ms: 200,
                created_at_ms: 200,
                updated_at_ms: 200,
            }],
        });

        items_store.update(cx, |s, cx| {
            s.apply_snapshot(Arc::clone(&items), cx);
        });
        items_store.update(cx, |s, cx| {
            s.apply_snapshot(Arc::clone(&items), cx);
        });

        let automations = Arc::new(BotAutomationsSnapshot {
            automations: vec![BotAutomationRecord {
                id: BotAutomationId::from("auto-1"),
                bot_id: bot_id.clone(),
                name: "Morning brief".to_string(),
                prompt: "Summarize updates".to_string(),
                schedule: BotAutomationSchedule::Daily { hour: 9, minute: 0 },
                timezone: None,
                target_mode: BotAutomationTargetMode::NewChat,
                precheck: None,
                enabled: true,
                once: false,
                missed_run_grace_ms: 60_000,
                next_run_at_ms: Some(1_000),
                last_run_at_ms: None,
                created_at_ms: 100,
                updated_at_ms: 100,
            }],
            recent_runs: Vec::new(),
        });

        auto_store.update(cx, |s, cx| {
            s.apply_snapshot(Arc::clone(&automations), cx);
        });
        auto_store.update(cx, |s, cx| {
            s.apply_snapshot(Arc::clone(&automations), cx);
        });
        assert_eq!(notify_count.get(), 1, "only catalog notifies AppState");
        assert_eq!(items_notifies.get(), 1);
        assert_eq!(auto_notifies.get(), 1);

        let after_snaps = store.read_with(cx, |s, app| {
            (
                s.data_revision(),
                s.settings_revision(),
                s.chats_catalog_revision(),
                s.feed_revision(),
                s.bots_revision(),
                s.bot_items_store().read(app).revision(),
                s.bot_automations_store().read(app).revision(),
            )
        });

        assert_eq!(after_snaps.0, base.0, "data_revision must not advance");
        assert_eq!(after_snaps.1, base.1, "settings_revision must not advance");
        assert_eq!(
            after_snaps.2, base.2,
            "chats_catalog_revision must not advance"
        );
        assert_eq!(after_snaps.3, base.3, "feed_revision must not advance");
        assert_eq!(after_snaps.4, base.4 + 1);
        assert_eq!(after_snaps.5, base.5 + 1);
        assert_eq!(after_snaps.6, base.6 + 1);

        // Register a Bot chat, verify SidebarSlice excludes it while active_workspace resolves
        // the BotHome workspace and toggling the right panel auto-opens the BotPanel tab.
        let bot_chat_id = ChatId::from("bot-chat-1");

        let bot_chat = ChatRecord {
            chat_id: bot_chat_id.clone(),
            workspace_id: bot_ws_id.clone(),
            provider_id: Some(ProviderId::from("claude")),
            provider_type: ProviderType::Claude,
            external_chat_id: "local-bot-chat-1".into(),
            cwd: dir.path().to_string_lossy().into_owned(),
            title: "Research Bot".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            pinned: false,
            chat_type: ChatType::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: 1,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta {
                bot_session: Some(BotSessionMeta {
                    bot_id: bot_id.clone(),
                    mode: BotSessionMode::Normal,
                    is_home_chat: true,
                    automation_id: None,
                    automation_run_id: None,
                }),
                ..ChatBackendMeta::default()
            },
            created_at_ms: 100,
            updated_at_ms: 100,
            last_activity_at_ms: None,
            archived_at_ms: None,
        };

        store.update(cx, |s, cx| {
            s.upsert_bot_chat_summary(bot_chat, true, false, cx);
        });

        let (sidebar_has_bot_chat, active_ws_id, bot_chats_len) = store.read_with(cx, |s, _| {
            (
                s.sidebar_slice()
                    .chats
                    .iter()
                    .any(|c| c.chat_id == bot_chat_id),
                s.active_workspace().map(|ws| ws.id.clone()),
                s.bot_chats(&bot_id).len(),
            )
        });

        assert!(!sidebar_has_bot_chat);
        assert_eq!(active_ws_id.as_ref(), Some(&bot_ws_id));
        assert_eq!(bot_chats_len, 1);

        let before_toggle = store.read_with(cx, |s, _| {
            (
                s.data_revision(),
                s.bots_revision(),
                s.right_panel_revision(),
            )
        });

        store.update(cx, |s, cx| {
            s.toggle_right_panel(&bot_chat_id, cx);
        });

        let (after_toggle, active_tab, is_open) = store.read_with(cx, |s, _| {
            let panel = s.right_panel_state(&bot_chat_id);

            (
                (
                    s.data_revision(),
                    s.bots_revision(),
                    s.right_panel_revision(),
                ),
                panel.active_tab,
                panel.open,
            )
        });

        assert!(is_open);
        assert_eq!(active_tab, Some(AuxTabId::BotPanel(bot_id)));
        assert_eq!(after_toggle.0, before_toggle.0);
        assert_eq!(after_toggle.1, before_toggle.1);
        assert_eq!(after_toggle.2, before_toggle.2 + 1);
    }

    #[test]
    fn background_view_lru_evicts_oldest_beyond_capacity() {
        use nmd_base::id::ChatId;

        use super::{BackgroundViewLru, MAX_CACHED_BACKGROUND_VIEWS};

        let mut lru = BackgroundViewLru::new(MAX_CACHED_BACKGROUND_VIEWS);
        let ids: Vec<_> = (0..7).map(|i| ChatId::from(format!("chat-{i}"))).collect();

        for id in &ids[..5] {
            assert_eq!(lru.touch(id.clone()), None);
        }

        assert_eq!(lru.len(), 5);

        // Touching chat-0 refreshes it so chat-1 becomes the oldest candidate for eviction.
        assert_eq!(lru.touch(ids[0].clone()), None);
        assert_eq!(lru.touch(ids[5].clone()), Some(ids[1].clone()));
        assert_eq!(lru.touch(ids[6].clone()), Some(ids[2].clone()));
        assert!(lru.contains(&ids[0]));
        assert!(!lru.contains(&ids[1]));
        assert!(!lru.contains(&ids[2]));
        assert_eq!(lru.len(), 5);
    }

    #[test]
    fn relative_time_refresh_delay_tracks_bucket_rollovers() {
        use super::{format_relative_time, next_relative_time_refresh_delay_ms};

        let base = 1_700_000_000_000;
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

    #[gpui::test]
    async fn host_events_reconcile_external_workspace_and_chat_mutations_idempotently(
        cx: &mut TestAppContext,
    ) {
        use std::sync::Arc;

        use gpui_tokio::Tokio;
        use nmd_base::id::{ChatId, ExternalChatId, WorkspaceId};
        use nmd_protocol::chat::ChatBackendMeta;
        use nmd_protocol::provider::ProviderType;
        use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
        use nmd_storage::records::{ChatRecord, WorkspaceConfig};

        cx.background_executor.allow_parking();
        cx.update(gpui_tokio::init);

        let dir = TempDir::new().expect("create temp dir");
        let bridge = AppRuntime::open_in_memory(dir.path()).expect("open in-memory bridge");
        let hydrated = bridge.hydrate_initial_state().expect("hydrate state");

        let store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, WindowAppearance::Dark, cx))
        });

        let store_weak = store.downgrade();

        cx.update(|cx| {
            bridge.boot_async_runtime(cx, move |outcome, async_cx| {
                let _ = store_weak.update(async_cx, |s, cx| s.mark_runtime_ready(outcome, cx));
            });
        });

        for _ in 0..80 {
            cx.run_until_parked();

            if store.read_with(cx, |s, _| s.runtime_ready()) {
                break;
            }

            cx.background_executor
                .timer(Duration::from_millis(10))
                .await;
        }

        assert!(store.read_with(cx, |s, _| s.runtime_ready()));

        let chat_runtime = bridge.chat_runtime().expect("chat runtime ready");
        let external_ws_id = WorkspaceId::from("ws-remote-sync");

        let external_ws = WorkspaceConfig {
            id: external_ws_id.clone(),
            name: "Remote Project".to_string(),
            root_path: dir.path().to_string_lossy().into_owned(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: None,
            workspace_type: WorkspaceType::Standard,
            bot_id: None,
            temporary: false,
            pinned: false,
            created_at_ms: 100,
            updated_at_ms: 100,
        };

        let rt_ws = Arc::clone(&chat_runtime);

        cx.update(|cx| {
            Tokio::spawn(cx, async move {
                rt_ws.upsert_workspace(&external_ws, None).await
            })
        })
        .await
        .expect("tokio join")
        .expect("upsert workspace");

        for _ in 0..40 {
            cx.run_until_parked();
            let synced = store.read_with(cx, |s, _| {
                s.workspaces().iter().any(|ws| ws.id == external_ws_id)
            });

            if synced {
                break;
            }

            cx.background_executor
                .timer(Duration::from_millis(10))
                .await;
        }

        store.read_with(cx, |s, _| {
            assert!(
                s.workspaces().iter().any(|ws| ws.id == external_ws_id),
                "WorkspacesChanged HostEvent must reconcile new remote workspace into AppState"
            );
        });

        let remote_chat_id = ChatId::from("chat-remote-sync");

        let remote_chat = ChatRecord {
            chat_id: remote_chat_id.clone(),
            workspace_id: external_ws_id.clone(),
            provider_id: None,
            provider_type: ProviderType::Claude,
            external_chat_id: ExternalChatId::from("local-chat-remote-sync"),
            cwd: dir.path().to_string_lossy().into_owned(),
            title: "Remote Created".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            pinned: false,
            chat_type: ChatType::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 200,
            updated_at_ms: 200,
            last_activity_at_ms: Some(200),
            archived_at_ms: None,
        };

        let rt_chat = Arc::clone(&chat_runtime);

        cx.update(|cx| {
            Tokio::spawn(
                cx,
                async move { rt_chat.persist_local_chat(&remote_chat).await },
            )
        })
        .await
        .expect("tokio join")
        .expect("create remote chat");

        for _ in 0..40 {
            cx.run_until_parked();
            let synced = store.read_with(cx, |s, _| {
                s.chats().iter().any(|c| c.chat_id == remote_chat_id)
            });

            if synced {
                break;
            }

            cx.background_executor
                .timer(Duration::from_millis(10))
                .await;
        }

        store.read_with(cx, |s, _| {
            assert!(
                s.chats().iter().any(|c| c.chat_id == remote_chat_id),
                "ChatSummaryChanged HostEvent must insert remote chat into AppState"
            );
        });

        let rt_del = Arc::clone(&chat_runtime);
        let del_id = remote_chat_id.clone();
        cx.update(|cx| Tokio::spawn(cx, async move { rt_del.delete_chat(&del_id).await }))
            .await
            .expect("tokio join")
            .expect("delete remote chat");

        for _ in 0..40 {
            cx.run_until_parked();
            let gone = store.read_with(cx, |s, _| {
                !s.chats().iter().any(|c| c.chat_id == remote_chat_id)
            });

            if gone {
                break;
            }

            cx.background_executor
                .timer(Duration::from_millis(10))
                .await;
        }

        store.read_with(cx, |s, _| {
            assert!(
                !s.chats().iter().any(|c| c.chat_id == remote_chat_id),
                "ChatDeleted HostEvent must remove deleted remote chat from AppState"
            );
        });
    }
}
