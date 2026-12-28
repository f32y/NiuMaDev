//! Narrow desktop shell state store coordinating workspaces, chat summaries, navigation history,
//! background view LRU eviction, and persisted preferences.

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
    WindowRuntimeState,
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

#[cfg(test)]
mod domain_tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::Hash;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use gpui::{
    App, AppContext, BorrowAppContext, Context, Entity, Global, SharedString, Subscription, Task,
    WindowAppearance,
};
use nmd_app_core::effective_coalesce_ms;
#[cfg(test)]
use nmd_app_core::summarize_busy_tabs;
use nmd_base::FieldPatch;
use nmd_base::id::{ChatId, ProviderId, TerminalId, TranscriptItemId, WorkspaceId};
use nmd_chat::usage::RefreshTokenUsageOptions;
use nmd_chat::workspace::sort_mcp_servers;
use nmd_i18n::{ResolvedLocale, UiLocale};
use nmd_platform::fonts::probe_installed_font_families;
use nmd_platform::path::normalize_path_for_compare;
use nmd_protocol::bot::BotCatalogSnapshot;
use nmd_protocol::chat::{StoredComposerDraft, TurnOutcome};
use nmd_protocol::provider::{DiscoveredProviderModel, ProviderStatusSnapshot};
#[cfg(test)]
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
    ensure_system_fonts_loaded, is_dark_window, resolve_default_mono_font_family,
    resolve_default_mono_font_family_with, resolve_default_ui_font_family,
    resolve_default_ui_font_family_with, system_font_catalog_snapshot,
};
use uuid::Uuid;

use self::chats::{ActiveTarget, ChatTeardown, PersistLayout, UnreadClear};
#[cfg(test)]
use self::models::count_closable_workspace_tabs;
use self::models::{
    FallbackActiveTarget, apply_workspace_tab_order, clamp_terminal_drawer_height,
    hydrate_right_panel_sizing, partition_pinned_first, resolve_fallback_active_target,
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

#[cfg(target_os = "windows")]
pub(crate) const WINDOWS_CAPTION_FONT_CANDIDATES: &[&str] =
    &["Segoe Fluent Icons", "Segoe MDL2 Assets"];

#[inline]
pub(super) fn bump(rev: &mut u64) {
    *rev = rev.wrapping_add(1);
}

pub(super) fn extend_unique<T, K: Eq + Hash>(
    dst: &mut Vec<T>,
    src: impl IntoIterator<Item = T>,
    key: impl Fn(&T) -> K,
) -> bool {
    let mut existing: HashSet<K> = dst.iter().map(&key).collect();
    let mut added = false;

    for item in src {
        if existing.insert(key(&item)) {
            dst.push(item);
            added = true;
        }
    }

    added
}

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

fn pick_installed_font(
    candidates: &[&'static str],
    flags: &[bool],
    fallback: fn() -> &'static str,
) -> SharedString {
    candidates
        .iter()
        .zip(flags.iter().copied())
        .find_map(|(&name, installed)| {
            (name.starts_with('.') || installed).then(|| SharedString::new_static(name))
        })
        .unwrap_or_else(|| SharedString::new_static(fallback()))
}

fn resolve_catalog_default_fonts(cx: &App) -> Option<(SharedString, SharedString)> {
    let (Some(catalog), _) = system_font_catalog_snapshot(cx) else {
        return None;
    };

    Some((
        resolve_default_ui_font_family_with(|name| catalog.contains_case_insensitive(name)),
        resolve_default_mono_font_family_with(|name| catalog.contains_case_insensitive(name)),
    ))
}

/// Launches a lightweight background OS probe for only the startup default font candidates
/// (UI, monospace, and Windows caption glyph font).
pub fn probe_platform_default_fonts_async(cx: &mut App) {
    if !cx.has_global::<PlatformFontDefaults>() {
        cx.set_global(PlatformFontDefaults::default());
    }

    let state = cx.global_mut::<PlatformFontDefaults>();

    if state.probe_started || state.resolved {
        return;
    }

    state.probe_started = true;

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

        let next_ui = pick_installed_font(
            DEFAULT_UI_FONT_CANDIDATES,
            &flags[..ui_len],
            default_ui_font_family,
        );

        let next_mono = pick_installed_font(
            DEFAULT_MONO_FONT_CANDIDATES,
            &flags[ui_len..ui_len + mono_len],
            default_mono_font_family,
        );

        #[cfg(target_os = "windows")]
        let next_caption = WINDOWS_CAPTION_FONT_CANDIDATES
            .iter()
            .zip(flags[ui_len + mono_len..].iter().copied())
            .find_map(|(&name, installed)| installed.then_some(name));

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
                cx.global_mut::<PlatformFontDefaults>()._probe_task = None;
                ensure_system_fonts_loaded(cx, false);
            }
        });
    });

    let state = cx.global_mut::<PlatformFontDefaults>();

    if !state.resolved {
        state._probe_task = Some(task);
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

struct DomainStores {
    health: Entity<ProviderHealthStore>,
    quota: Entity<QuotaStore>,
    usage: Entity<TokenUsageStore>,
    bot_items: Entity<BotItemsStore>,
    bot_automations: Entity<BotAutomationsStore>,
    window: Entity<WindowRuntimeState>,
}

impl DomainStores {
    fn new(runtime: &AppRuntime, prefs: &AppPreferences, cx: &mut Context<AppState>) -> Self {
        Self {
            health: cx.new(|_| ProviderHealthStore::new()),
            quota: cx.new(|_| QuotaStore::new(runtime.clone(), prefs.quota_display_mode)),
            usage: cx.new(|_| TokenUsageStore::new(runtime.clone())),
            bot_items: cx.new(|_| BotItemsStore::new()),
            bot_automations: cx.new(|_| BotAutomationsStore::new()),
            window: cx.new(|_| WindowRuntimeState::new(prefs.frame_rate_limit)),
        }
    }

    fn set_window_visible(&self, visible: bool, cx: &mut Context<AppState>) {
        self.window
            .update(cx, |rt, cx| rt.set_window_visible(visible, cx));
        self.quota
            .update(cx, |s, cx| s.set_window_visible(visible, cx));
        self.usage
            .update(cx, |s, cx| s.set_window_visible(visible, cx));
        self.bot_items
            .update(cx, |s, cx| s.set_window_visible(visible, cx));
        self.bot_automations
            .update(cx, |s, cx| s.set_window_visible(visible, cx));
        self.health
            .update(cx, |s, cx| s.set_window_visible(visible, cx));
    }

    fn set_window_active(&self, active: bool, cx: &mut Context<AppState>) {
        self.quota.update(cx, |s, _| s.set_window_active(active));
        self.usage.update(cx, |s, _| s.set_window_active(active));
    }
}

#[derive(Default)]
struct AppRevisions {
    data: u64,
    settings: u64,
    chats_catalog: u64,
    feed: u64,
    providers: u64,
    bots: u64,
    terminal_prefs: u64,
    sidebar_width: u64,
    drawer_height: u64,
    right_panel: u64,
    right_panel_width: u64,
    pending_jump: u64,
}

impl AppRevisions {
    fn bump(&mut self, change: StateChange) {
        const ISOLATED_REVISIONS: u16 = StateChange::BOTS.0;

        if (change.0 & !ISOLATED_REVISIONS) != 0 {
            bump(&mut self.data);
        }

        if change.contains(StateChange::SETTINGS) {
            bump(&mut self.settings);
        }

        if change.contains(StateChange::CHATS_CATALOG) {
            bump(&mut self.chats_catalog);
        }

        if change.contains(StateChange::FEED) {
            bump(&mut self.feed);
        }

        if change.contains(StateChange::BOTS) {
            bump(&mut self.bots);
        }
    }
}

struct ShellLayoutState {
    sidebar_open: bool,
    sidebar_width: f32,
    drawer_height: u32,
    collapsed_ws: Vec<WorkspaceId>,
    tab_order: BTreeMap<WorkspaceId, Vec<String>>,
    window_bounds: Option<PersistedWindowBounds>,
}

struct SelectionState {
    surface: ActiveSurface,
    workspace_id: Option<WorkspaceId>,
    chat_id: Option<ChatId>,
    terminal_id: Option<TerminalId>,
    nav: NavHistory,
    bg_views: BackgroundViewLru,
    last_evicted_chat: Option<ChatId>,
}

struct RightPanelState {
    sizing: RightPanelSizing,
    panels: HashMap<ChatId, ChatRightPanelState>,
}

struct SettingsState {
    prefs: AppPreferences,
    providers: Vec<ProviderConfig>,
    global_env: Vec<ProviderEnvVar>,
    model_caches: BTreeMap<ProviderId, Vec<DiscoveredProviderModel>>,
    custom_themes: Vec<CustomThemeFile>,
    mcp_servers: Vec<McpServerConfig>,
    trusts: Vec<RepoScriptTrustRecord>,
    detected_profiles: Vec<TerminalProfile>,
    onboarding_done: bool,
}

struct HostEnvState {
    appearance: WindowAppearance,
    locale: ResolvedLocale,
    contrast: ThemeContrast,
    ui_font: SharedString,
    mono_font: SharedString,
    visible: bool,
    active: bool,
    refresh_interval: Option<Duration>,
    runtime_ready: bool,
    runtime_error: Option<String>,
    last_quota_focus_ms: u64,
}

#[derive(Default)]
struct PendingState {
    warm_chats: HashSet<ChatId>,
    jump: Option<PendingChatJump>,
    term_meta: HashMap<TerminalId, (String, String, String)>,
    term_meta_task: Option<Task<()>>,
    bot_task: Option<Task<()>>,
    host_task: Option<Task<()>>,
    recent_turn_attention: HashMap<ChatId, (TurnOutcome, Instant)>,
    approval_subagent_labels: HashMap<ChatId, String>,
    unread_chats: HashSet<ChatId>,
}

/// Top-level GPUI metadata store backing the desktop shell.
pub struct AppState {
    runtime: AppRuntime,
    workspaces: Vec<WorkspaceConfig>,
    bot_home_workspaces: Vec<WorkspaceConfig>,
    removed_workspaces: Vec<WorkspaceConfig>,
    bot_catalog: Arc<BotCatalogSnapshot>,
    chats: Vec<ChatSummary>,
    terminals: Vec<TerminalSummary>,
    external_sync_statuses: HashMap<ChatId, ExternalChatSyncStatus>,
    drafts: HashMap<ChatId, StoredComposerDraft>,
    stores: DomainStores,
    revs: AppRevisions,
    layout: ShellLayoutState,
    sel: SelectionState,
    rp: RightPanelState,
    cfg: SettingsState,
    host: HostEnvState,
    pending: PendingState,
    _font_subs: [Subscription; 2],
    #[cfg(test)]
    notification_sink: Option<DesktopNotificationSink>,
}

macro_rules! delegate_getters {
    ($(
        $(#[$meta:meta])*
        $vis:vis fn $name:ident$(<$lt:lifetime>)?(&$this:ident $(, $arg:ident : $arg_ty:ty)*) -> $ret:ty { $expr:expr }
    )*) => {
        $(
            $(#[$meta])*
            $vis fn $name$(<$lt>)?(&$this $(, $arg : $arg_ty)*) -> $ret {
                $expr
            }
        )*
    };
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
        let mut chats: Vec<ChatSummary> =
            hydrated.chats.into_iter().map(ChatSummary::from).collect();

        let ws_roots: HashMap<&WorkspaceId, &str> = workspaces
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
                if let Some(&root) = ws_roots.get(&summary.workspace_id) {
                    summary.cwd = root.to_string();
                }
                summary
            })
            .collect();

        let ui = hydrated.persisted_app_state.desktop_ui;
        let prefs = hydrated.persisted_app_state.preferences;

        let drafts = hydrated
            .persisted_app_state
            .drafts
            .into_iter()
            .filter(|(_, d)| !d.is_empty())
            .collect();

        let has_user_data = !workspaces.is_empty()
            || !chats.is_empty()
            || !hydrated.provider_model_caches.is_empty();
        let onboarding_done = ui.onboarding_completed || has_user_data;
        let persist_legacy_onboarding = !ui.onboarding_completed && has_user_data;

        let mut collapsed_ws = ui.collapsed_workspace_ids;
        collapsed_ws.sort_by(|l, r| l.as_str().cmp(r.as_str()));
        collapsed_ws.dedup();

        let mut tab_order = ui.workspace_tab_order;
        apply_workspace_tab_order(&mut chats, &terminals, &workspaces, &mut tab_order);

        let initial_target = ui
            .active_terminal_id
            .and_then(|id| {
                terminals
                    .iter()
                    .find(|t| t.id == id && t.is_workspace_tab())
                    .map(|t| FallbackActiveTarget::Terminal(t.workspace_id.clone(), t.id.clone()))
            })
            .or_else(|| {
                ui.active_chat_id.and_then(|id| {
                    chats.iter().find(|c| c.chat_id == id).map(|c| {
                        FallbackActiveTarget::Chat(c.workspace_id.clone(), c.chat_id.clone())
                    })
                })
            })
            .or_else(|| {
                resolve_fallback_active_target(
                    ui.active_workspace_id.as_ref(),
                    &workspaces,
                    &hydrated.bot_home_workspaces,
                    &tab_order,
                    &chats,
                    &terminals,
                )
            })
            .or_else(|| {
                chats
                    .first()
                    .map(|c| FallbackActiveTarget::Chat(c.workspace_id.clone(), c.chat_id.clone()))
            });

        let (ui_font, mono_font) = if let Some(d) = cx
            .try_global::<PlatformFontDefaults>()
            .filter(|d| d.resolved)
        {
            (
                d.default_ui_font_family.clone(),
                d.default_mono_font_family.clone(),
            )
        } else if let Some(fonts) = resolve_catalog_default_fonts(cx) {
            fonts
        } else {
            (
                resolve_default_ui_font_family(&[]),
                resolve_default_mono_font_family(&[]),
            )
        };

        let platform_font_sub = cx.observe_global::<PlatformFontDefaults>(|this, cx| {
            if let Some(d) = cx
                .try_global::<PlatformFontDefaults>()
                .filter(|d| d.resolved)
            {
                let (ui, mono) = (
                    d.default_ui_font_family.clone(),
                    d.default_mono_font_family.clone(),
                );
                this.apply_resolved_default_fonts(ui, mono, cx);
            }
        });

        let font_catalog_sub = cx.observe_global::<SystemFontCatalogStore>(|this, cx| {
            if let Some((ui, mono)) = resolve_catalog_default_fonts(cx) {
                this.apply_resolved_default_fonts(ui, mono, cx);
            }
        });

        let stores = DomainStores::new(&runtime, &prefs, cx);
        let contrast = contrast_from_preference(prefs.theme_contrast);

        let mut store = Self {
            runtime,
            workspaces,
            bot_home_workspaces: hydrated.bot_home_workspaces,
            removed_workspaces: hydrated.removed_workspaces,
            bot_catalog: Arc::new(BotCatalogSnapshot::default()),
            chats,
            terminals,
            external_sync_statuses: HashMap::new(),
            drafts,
            stores,
            revs: AppRevisions::default(),
            layout: ShellLayoutState {
                sidebar_open: !ui.sidebar_collapsed,
                sidebar_width: clamp_sidebar_width(ui.sidebar_width as f32),
                drawer_height: clamp_terminal_drawer_height(ui.terminal_drawer_height),
                collapsed_ws,
                tab_order,
                window_bounds: ui.window_bounds,
            },
            sel: SelectionState {
                surface: ActiveSurface::Workspace,
                workspace_id: None,
                chat_id: None,
                terminal_id: None,
                nav: NavHistory::default(),
                bg_views: BackgroundViewLru::default(),
                last_evicted_chat: None,
            },
            rp: RightPanelState {
                sizing: hydrate_right_panel_sizing(ui.right_panel_width_bps, ui.right_panel_width),
                panels: HashMap::new(),
            },
            cfg: SettingsState {
                prefs,
                providers: hydrated.providers,
                global_env: hydrated.global_env,
                model_caches: hydrated.provider_model_caches,
                custom_themes: hydrated.custom_themes,
                mcp_servers: hydrated.mcp_servers,
                trusts: hydrated.repo_script_trusts,
                detected_profiles: Vec::new(),
                onboarding_done,
            },
            host: HostEnvState {
                appearance: system_appearance,
                locale: initial_system_locale(),
                contrast,
                ui_font,
                mono_font,
                visible: true,
                active: true,
                refresh_interval: None,
                runtime_ready: false,
                runtime_error: None,
                last_quota_focus_ms: 0,
            },
            pending: PendingState::default(),
            _font_subs: [platform_font_sub, font_catalog_sub],
            #[cfg(test)]
            notification_sink: None,
        };

        if let Some(target) = initial_target {
            store.activate_selection(target.into(), false, UnreadClear::None, None, cx);
        }

        store.sel.nav = NavHistory::new(store.current_nav_target());

        store.apply_theme(cx);
        store.apply_locale(cx);
        store.sync_stream_coalesce();

        if persist_legacy_onboarding {
            store.persist_desktop_ui(DesktopUiStatePatch {
                onboarding_completed: Some(true),
                ..DesktopUiStatePatch::default()
            });
        }

        apply_keybindings(&store.cfg.prefs.keybindings, cx);
        cx.set_reduce_motion(store.cfg.prefs.reduce_motion);

        store
    }

    delegate_getters! {
        pub fn runtime(&self) -> &AppRuntime { &self.runtime }
        pub fn data_revision(&self) -> u64 { self.revs.data }
        pub fn settings_revision(&self) -> u64 { self.revs.settings }
        pub fn chats_catalog_revision(&self) -> u64 { self.revs.chats_catalog }
        pub fn feed_revision(&self) -> u64 { self.revs.feed }
        pub fn sidebar_width_revision(&self) -> u64 { self.revs.sidebar_width }
        pub fn drawer_height_revision(&self) -> u64 { self.revs.drawer_height }
        pub fn terminal_prefs_revision(&self) -> u64 { self.revs.terminal_prefs }
        pub fn providers_revision(&self) -> u64 { self.revs.providers }
        pub fn quota_store(&self) -> &Entity<QuotaStore> { &self.stores.quota }
        pub fn token_usage_store(&self) -> &Entity<TokenUsageStore> { &self.stores.usage }
        pub fn bot_items_store(&self) -> &Entity<BotItemsStore> { &self.stores.bot_items }
        pub fn bot_automations_store(&self) -> &Entity<BotAutomationsStore> { &self.stores.bot_automations }
        pub fn provider_health_store(&self) -> &Entity<ProviderHealthStore> { &self.stores.health }
        pub fn window_runtime(&self) -> &Entity<WindowRuntimeState> { &self.stores.window }
        pub fn workspaces(&self) -> &[WorkspaceConfig] { &self.workspaces }
        pub fn providers(&self) -> &[ProviderConfig] { &self.cfg.providers }
        pub fn global_env(&self) -> &[ProviderEnvVar] { &self.cfg.global_env }
        pub fn default_provider_id(&self) -> &ProviderId { &self.cfg.prefs.default_provider_id }
        pub fn chats(&self) -> &[ChatSummary] { &self.chats }
        pub fn terminals(&self) -> &[TerminalSummary] { &self.terminals }
        pub fn active_workspace_id(&self) -> Option<&WorkspaceId> { self.sel.workspace_id.as_ref() }
        pub fn active_chat_id(&self) -> Option<&ChatId> { self.sel.chat_id.as_ref() }
        pub fn active_surface(&self) -> ActiveSurface { self.sel.surface }
        pub fn sidebar_open(&self) -> bool { self.layout.sidebar_open }
        pub fn sidebar_width(&self) -> f32 { self.layout.sidebar_width }
        pub fn terminal_drawer_height(&self) -> u32 { self.layout.drawer_height }
        pub fn preferences(&self) -> &AppPreferences { &self.cfg.prefs }
        pub fn custom_themes(&self) -> &[CustomThemeFile] { &self.cfg.custom_themes }
        pub fn mcp_servers(&self) -> &[McpServerConfig] { &self.cfg.mcp_servers }
        pub fn detected_terminal_profiles(&self) -> &[TerminalProfile] { &self.cfg.detected_profiles }
        pub fn should_show_onboarding_on_startup(&self) -> bool { !self.cfg.onboarding_done }
        pub fn is_window_visible(&self) -> bool { self.host.visible }
        pub fn display_refresh_interval(&self) -> Option<Duration> { self.host.refresh_interval }
        pub fn runtime_ready(&self) -> bool { self.host.runtime_ready }
        pub fn runtime_error(&self) -> Option<&str> { self.host.runtime_error.as_deref() }
        pub fn background_views(&self) -> &BackgroundViewLru { &self.sel.bg_views }
        pub fn default_ui_font_family(&self) -> &SharedString { &self.host.ui_font }
        pub fn default_mono_font_family(&self) -> &SharedString { &self.host.mono_font }
        pub fn provider_models(&self, id: &ProviderId) -> &[DiscoveredProviderModel] { self.cfg.model_caches.get(id).map_or(&[], Vec::as_slice) }
        pub fn provider_model_notice<'a>(&self, id: &ProviderId, cx: &'a App) -> Option<&'a ProviderModelNotice> { self.stores.health.read(cx).model_notice(id) }
        pub fn is_provider_models_refreshing(&self, id: &ProviderId, cx: &App) -> bool { self.stores.health.read(cx).is_models_refreshing(id) }
        pub fn provider_status<'a>(&self, id: &ProviderId, cx: &'a App) -> Option<&'a ProviderStatusSnapshot> { self.stores.health.read(cx).status(id) }
        pub fn providers_last_checked_ms(&self, cx: &App) -> Option<u64> { self.stores.health.read(cx).last_checked_ms() }
        pub fn repo_script_trust_for(&self, ws_id: &WorkspaceId) -> Option<&RepoScriptTrustRecord> { self.cfg.trusts.iter().find(|r| &r.workspace_id == ws_id) }
        pub fn workspace_by_id(&self, id: &WorkspaceId) -> Option<&WorkspaceConfig> { self.workspaces.iter().chain(&self.bot_home_workspaces).find(|ws| &ws.id == id) }
        pub fn active_workspace(&self) -> Option<&WorkspaceConfig> { self.sel.workspace_id.as_ref().and_then(|id| self.workspace_by_id(id)) }
        pub fn active_chat(&self) -> Option<&ChatSummary> { self.sel.chat_id.as_ref().and_then(|id| self.chat_ref(id)) }
        pub fn can_archive_chat_id(&self, chat_id: &ChatId) -> bool { self.chat_ref(chat_id).is_some_and(ChatSummary::has_content) }
        #[cfg(test)]
        pub fn closable_tab_count_in_workspace(&self, ws_id: &WorkspaceId) -> usize { count_closable_workspace_tabs(ws_id, &self.chats, &self.terminals) }
        pub fn terminal_by_id(&self, id: &TerminalId) -> Option<&TerminalSummary> { self.terminals.iter().find(|t| &t.id == id) }
        pub fn active_terminal(&self) -> Option<&TerminalSummary> { self.sel.terminal_id.as_ref().and_then(|id| self.terminals.iter().find(|t| &t.id == id && t.is_workspace_tab())) }
        pub fn chat_drawer(&self, chat_id: &ChatId) -> Option<&TerminalSummary> { self.terminals.iter().find(|t| t.drawer_chat_id() == Some(chat_id)) }
        pub fn merged_terminal_profiles(&self) -> Vec<TerminalProfile> { merge_profiles(&self.cfg.detected_profiles, &self.cfg.prefs.terminal.profiles) }
        pub fn workspace_tabs(&self, ws_id: &WorkspaceId) -> Vec<WorkspaceTabRef> { resolve_workspace_tabs(ws_id, &self.layout.tab_order, &self.chats, &self.terminals) }
        pub fn provider_by_id(&self, id: &ProviderId) -> Option<&ProviderConfig> { self.cfg.providers.iter().find(|p| &p.id == id) }
        pub fn busy_chat_count(&self) -> usize { self.chats.iter().filter(|c| is_chat_busy(c)).count() }
        #[cfg(test)]
        pub fn onboarding_completed(&self) -> bool { self.cfg.onboarding_done }
        #[cfg(test)]
        pub fn frame_rate_limit(&self) -> FrameRateLimit { self.cfg.prefs.frame_rate_limit }
        #[cfg(test)]
        pub fn active_terminal_id(&self) -> Option<&TerminalId> { self.sel.terminal_id.as_ref() }
        #[cfg(test)]
        pub fn can_go_back(&self) -> bool { self.sel.nav.can_go_back() }
        #[cfg(test)]
        pub fn can_go_forward(&self) -> bool { self.sel.nav.can_go_forward() }
        #[cfg(test)]
        pub fn is_workspace_collapsed(&self, ws_id: &WorkspaceId) -> bool { self.layout.collapsed_ws.binary_search_by(|id| id.as_str().cmp(ws_id.as_str())).is_ok() }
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
        self.pending.jump = Some(PendingChatJump {
            chat_id,
            item_id,
            seq,
            turn,
        });

        bump(&mut self.revs.pending_jump);
    }

    /// Consumes the pending jump request if it targets `chat_id`.
    pub fn take_pending_chat_jump(&mut self, chat_id: &ChatId) -> Option<PendingChatJump> {
        self.pending.jump.take_if(|p| &p.chat_id == chat_id)
    }

    pub fn set_onboarding_completed(&mut self, completed: bool, cx: &mut Context<Self>) {
        if self.cfg.onboarding_done != completed {
            self.cfg.onboarding_done = completed;
            self.persist_desktop_ui(DesktopUiStatePatch {
                onboarding_completed: Some(completed),
                ..DesktopUiStatePatch::default()
            });
            self.notify_changed(StateChange::SETTINGS, cx);
        }
    }

    fn resolve_provider(&self, preferred_id: &ProviderId) -> Option<&ProviderConfig> {
        self.cfg
            .providers
            .iter()
            .find(|p| p.enabled && &p.id == preferred_id)
            .or_else(|| self.cfg.providers.iter().find(|p| p.enabled))
            .or_else(|| self.cfg.providers.first())
    }

    pub fn default_provider_for_workspace(
        &self,
        workspace: &WorkspaceConfig,
    ) -> Option<&ProviderConfig> {
        let preferred = workspace
            .default_provider_id
            .as_ref()
            .unwrap_or(&self.cfg.prefs.default_provider_id);
        self.resolve_provider(preferred)
    }

    pub fn default_provider(&self) -> Option<&ProviderConfig> {
        self.active_workspace().map_or_else(
            || self.resolve_provider(&self.cfg.prefs.default_provider_id),
            |ws| self.default_provider_for_workspace(ws),
        )
    }

    /// Resolves `(workspace_id, provider_id, is_side_chat)` for either a main or side chat.
    pub fn chat_workspace_and_provider(
        &self,
        chat_id: &ChatId,
    ) -> Option<(WorkspaceId, ProviderId, bool)> {
        if let Some(chat) = self.chat_ref(chat_id) {
            return Some((chat.workspace_id.clone(), chat.provider_id.clone(), false));
        }

        self.find_side_chat(chat_id)
            .map(|side| (side.workspace_id.clone(), side.provider_id.clone(), true))
    }

    pub fn effective_default_terminal_profile(&self) -> Option<TerminalProfile> {
        let merged = self.merged_terminal_profiles();
        resolve_effective_default_profile(
            &merged,
            self.cfg.prefs.terminal.default_profile_id.as_ref(),
        )
        .cloned()
    }

    pub(super) fn uncollapse_workspace(&mut self, workspace_id: &WorkspaceId) {
        self.layout.collapsed_ws.retain(|id| id != workspace_id);
    }

    pub fn mark_runtime_ready(&mut self, outcome: Result<(), String>, cx: &mut Context<Self>) {
        match outcome {
            Ok(()) => {
                self.host.runtime_ready = true;
                self.host.runtime_error = None;
                let app_weak = cx.weak_entity();
                self.stores
                    .quota
                    .update(cx, |s, cx| s.start_watchers(app_weak, cx));
                self.stores.usage.update(cx, |s, cx| s.start_watchers(cx));
                self.start_bot_watchers(cx);
                self.start_host_event_watcher(cx);
            }
            Err(message) => {
                self.host.runtime_ready = false;
                self.host.runtime_error = Some(message);
            }
        }

        self.notify_changed(StateChange::ALL, cx);
    }

    pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.host.visible == visible {
            return;
        }

        self.host.visible = visible;
        self.sync_stream_coalesce();
        self.stores.set_window_visible(visible, cx);

        if visible {
            if self.clear_foreground_chat_unread(cx) {
                self.revs.bump(StateChange::FEED);
            }
            cx.notify();
        }
    }

    pub fn set_window_active(&mut self, active: bool, cx: &mut Context<Self>) {
        self.host.active = active;
        self.stores.set_window_active(active, cx);

        if !active {
            return;
        }

        let unread_cleared = self.clear_foreground_chat_unread(cx);
        self.notify_if(unread_cleared, StateChange::FEED, cx);

        if self.host.runtime_ready && self.runtime.data_dir().is_some() {
            let now = now_ms();

            if now.saturating_sub(self.host.last_quota_focus_ms) >= 2_000 {
                self.host.last_quota_focus_ms = now;
                self.refresh_provider_quotas(None, false, cx);
                self.refresh_token_usage(RefreshTokenUsageOptions::default(), cx);
            }
        }
    }

    pub(super) fn is_foreground_chat(&self, chat_id: &ChatId) -> bool {
        self.host.visible
            && self.host.active
            && self.sel.surface == ActiveSurface::Workspace
            && self.sel.terminal_id.is_none()
            && self.sel.chat_id.as_ref() == Some(chat_id)
    }

    pub(super) fn clear_foreground_chat_unread(&mut self, cx: &App) -> bool {
        let Some(active_id) = self.sel.chat_id.clone() else {
            return false;
        };

        if !self.is_foreground_chat(&active_id) {
            return false;
        }

        self.pending.unread_chats.remove(&active_id);

        #[cfg(not(test))]
        dismiss_os_notification(&active_id, cx);
        #[cfg(test)]
        let _ = cx;

        let Some(chat) = self.chat_mut(&active_id) else {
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
        if self.host.refresh_interval != interval {
            self.host.refresh_interval = interval;
            self.sync_stream_coalesce();
            self.stores
                .window
                .update(cx, |rt, cx| rt.set_display_refresh_interval(interval, cx));
        }
    }

    fn sync_stream_coalesce(&self) {
        self.runtime
            .chat_runtime_ref()
            .set_stream_coalesce_ms(effective_coalesce_ms(
                self.cfg.prefs.frame_rate_limit,
                self.host.visible,
                self.host.refresh_interval,
            ));
    }

    pub fn set_system_appearance(&mut self, appearance: WindowAppearance, cx: &mut Context<Self>) {
        if self.host.appearance != appearance {
            self.host.appearance = appearance;
            self.apply_theme(cx);
            self.notify_changed(StateChange::SETTINGS, cx);
        }
    }

    pub fn resolved_appearance(&self) -> ThemeAppearance {
        match self.cfg.prefs.theme {
            ThemePreference::System if is_dark_window(self.host.appearance) => {
                ThemeAppearance::Dark
            }
            ThemePreference::System | ThemePreference::Light => ThemeAppearance::Light,
            ThemePreference::Dark => ThemeAppearance::Dark,
        }
    }

    pub fn resolved_locale(&self) -> ResolvedLocale {
        match self.cfg.prefs.locale {
            LocalePreference::System => self.host.locale,
            LocalePreference::En => ResolvedLocale::En,
            LocalePreference::ZhCn => ResolvedLocale::ZhCn,
        }
    }

    #[cfg(test)]
    pub fn busy_tab_count(&self) -> usize {
        summarize_busy_tabs(&self.chats, &self.terminals, None, false, false).busy_tab_count
    }

    pub fn set_window_bounds(&mut self, bounds: PersistedWindowBounds) {
        if self.layout.window_bounds != Some(bounds) {
            self.layout.window_bounds = Some(bounds);
            self.persist_desktop_ui(DesktopUiStatePatch {
                window_bounds: FieldPatch::Set(bounds),
                ..DesktopUiStatePatch::default()
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn set_system_locale_for_test(
        &mut self,
        locale: ResolvedLocale,
        cx: &mut Context<Self>,
    ) {
        self.host.locale = locale;
        self.apply_locale(cx);
        self.notify_changed(StateChange::SETTINGS, cx);
    }

    pub fn apply_theme(&self, cx: &mut App) {
        let appearance = self.resolved_appearance();
        let prefs = &self.cfg.prefs;

        let theme_id = match appearance {
            ThemeAppearance::Light => prefs.light_theme_id.as_str(),
            ThemeAppearance::Dark => prefs.dark_theme_id.as_str(),
        };

        let builtins = builtin_themes();

        let selected = self
            .cfg
            .custom_themes
            .iter()
            .chain(builtins)
            .find(|t| t.id.as_str() == theme_id)
            .unwrap_or(&builtins[0]);

        let (resolved, diff_theme) = resolve_theme_from_file(
            selected,
            appearance,
            self.host.contrast,
            prefs.accent_color.as_deref(),
            prefs.diff_palette,
            MotionConfig::new(prefs.reduce_motion),
            TypographyScale::new(prefs.font_size, prefs.transcript_font_size),
        );

        let resolved = resolved
            .with_default_font_families(self.host.ui_font.clone(), self.host.mono_font.clone())
            .with_ui_font_family(prefs.ui_font_family.as_deref())
            .with_mono_font_family(prefs.mono_font_family.as_deref())
            .with_prose_font_family(prefs.chat_font_family.as_deref())
            .with_code_theme(Some(prefs.code_theme.as_str()));

        cx.set_text_rendering_mode(text_rendering_mode_for_antialiasing(
            prefs.font_antialiasing,
        ));
        cx.set_global(resolved);
        cx.set_global(diff_theme);
    }

    fn apply_resolved_default_fonts(
        &mut self,
        next_ui: SharedString,
        next_mono: SharedString,
        cx: &mut Context<Self>,
    ) {
        if self.host.ui_font == next_ui && self.host.mono_font == next_mono {
            return;
        }

        let mono_changed = self.host.mono_font != next_mono;
        self.host.ui_font = next_ui;
        self.host.mono_font = next_mono;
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
        self.layout.sidebar_open = !self.layout.sidebar_open;
        self.persist_desktop_ui(DesktopUiStatePatch {
            sidebar_collapsed: Some(!self.layout.sidebar_open),
            ..DesktopUiStatePatch::default()
        });
        self.notify_changed(StateChange::LAYOUT, cx);
    }

    pub fn set_sidebar_width_live(&mut self, width: f32, cx: &mut Context<Self>) {
        let clamped = clamp_sidebar_width(width);

        if (self.layout.sidebar_width - clamped).abs() >= 0.5 {
            self.layout.sidebar_width = clamped;
            bump(&mut self.revs.sidebar_width);
            self.notify_if_visible(cx);
        }
    }

    pub fn commit_sidebar_width(&mut self, width: f32, cx: &mut Context<Self>) {
        let clamped = clamp_sidebar_width(width);
        self.layout.sidebar_width = clamped;
        bump(&mut self.revs.sidebar_width);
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
        match self
            .layout
            .collapsed_ws
            .binary_search_by(|id| id.as_str().cmp(workspace_id.as_str()))
        {
            Ok(idx) => {
                self.layout.collapsed_ws.remove(idx);
            }
            Err(idx) => {
                self.layout.collapsed_ws.insert(idx, workspace_id.clone());
            }
        }

        self.persist_desktop_ui(DesktopUiStatePatch {
            collapsed_workspace_ids: Some(self.layout.collapsed_ws.clone()),
            ..DesktopUiStatePatch::default()
        });
        self.notify_changed(StateChange::LAYOUT, cx);
    }

    pub fn set_surface(&mut self, surface: ActiveSurface, cx: &mut Context<Self>) {
        if self.sel.surface == surface {
            return;
        }

        self.sel.surface = surface;

        if surface == ActiveSurface::Workspace {
            self.clear_foreground_chat_unread(cx);
        }

        self.sel.nav.push(self.current_nav_target());
        self.notify_changed(StateChange::FEED.union(StateChange::LAYOUT), cx);
    }

    pub fn open_directory_from_shell(
        &mut self,
        path: &Path,
        cx: &mut Context<Self>,
    ) -> Result<WorkspaceConfig> {
        let key = normalize_path_for_compare(&path.to_string_lossy());

        if let Some(existing) = self
            .workspaces
            .iter()
            .find(|ws| normalize_path_for_compare(&ws.root_path) == key)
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
        let Some(ws) = self.workspaces.iter_mut().find(|ws| &ws.id == workspace_id) else {
            bail!("workspace not found");
        };

        if !ws.temporary {
            return Ok(false);
        }

        let now = now_ms();
        ws.temporary = false;
        ws.updated_at_ms = now;
        let ws_id = workspace_id.clone();
        self.runtime
            .db_write_detached(move |db| db.set_workspace_temporary(&ws_id, false, now));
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

        let target_key = normalize_path_for_compare(&trimmed_path);

        if let Some(idx) = self
            .workspaces
            .iter()
            .position(|ws| normalize_path_for_compare(&ws.root_path) == target_key)
        {
            let promoted = !temporary && self.workspaces[idx].temporary;

            if promoted {
                let now = now_ms();
                let existing_id = self.workspaces[idx].id.clone();
                let ws_id = existing_id.clone();
                self.runtime
                    .db_write_detached(move |db| db.set_workspace_temporary(&ws_id, false, now));
                self.workspaces[idx].temporary = false;
                self.workspaces[idx].updated_at_ms = now;
            }

            let existing = self.workspaces[idx].clone();
            let selection_changed = self.apply_workspace_selection(&existing.id, cx);

            if promoted {
                self.notify_changed(StateChange::SETTINGS.union(StateChange::FEED), cx);
            } else {
                self.notify_if(selection_changed, StateChange::FEED, cx);
            }

            return Ok(existing);
        }

        let now = now_ms();

        let trimmed_name = raw_name
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);

        let (workspace, restored) = if let Some(idx) = self
            .removed_workspaces
            .iter()
            .position(|ws| normalize_path_for_compare(&ws.root_path) == target_key)
        {
            let mut ws = self.removed_workspaces.remove(idx);

            if let Some(name) = trimmed_name {
                ws.name = name;
            }

            ws.root_path = trimmed_path;
            ws.temporary = temporary;
            ws.pinned = false;
            ws.updated_at_ms = now;

            (ws, true)
        } else {
            let name = trimmed_name.unwrap_or_else(|| {
                Path::new(&trimmed_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or("Workspace")
                    .to_string()
            });

            let ws = WorkspaceConfig {
                id: WorkspaceId::from(Uuid::new_v4().to_string()),
                name,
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
            self.runtime.upsert_workspace(&ws);

            (ws, false)
        };

        self.workspaces.push(workspace.clone());

        self.activate_selection(
            ActiveTarget::Workspace(workspace.id.clone()),
            true,
            UnreadClear::None,
            Some(PersistLayout::Selection),
            cx,
        );

        self.notify_changed(
            StateChange::SETTINGS
                .union(StateChange::CHATS_CATALOG)
                .union(StateChange::FEED),
            cx,
        );

        if restored {
            let restore_fut = self
                .runtime
                .restore_workspace_and_hydrate(workspace.clone(), cx);

            cx.spawn(async move |this, cx| {
                if let Ok(data) = restore_fut.await {
                    let _ = this.update(cx, |s, cx| s.apply_restored_workspace_data(data, cx));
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

        let added_chats = extend_unique(
            &mut self.chats,
            restored.chats.into_iter().map(ChatSummary::from),
            |c| c.chat_id.clone(),
        );

        let added_terminals = extend_unique(
            &mut self.terminals,
            restored.terminals.into_iter().map(|record| {
                let mut summary = TerminalSummary::from(record);
                if !ws_root.trim().is_empty() {
                    summary.cwd = ws_root.clone();
                }
                summary
            }),
            |t| t.id.clone(),
        );

        let mut added_drafts = false;

        for (chat_id, draft) in restored.drafts {
            if !draft.is_empty() && !self.drafts.contains_key(&chat_id) {
                self.drafts.insert(chat_id, draft);
                added_drafts = true;
            }
        }

        let added_mcp = extend_unique(&mut self.cfg.mcp_servers, restored.mcp_servers, |s| {
            s.id.clone()
        });

        if added_mcp {
            self.cfg.mcp_servers = sort_mcp_servers(&self.cfg.mcp_servers);
        }

        let added_trusts = extend_unique(&mut self.cfg.trusts, restored.repo_script_trusts, |t| {
            (t.workspace_id.clone(), t.target_key.clone())
        });

        if added_chats || added_terminals {
            apply_workspace_tab_order(
                &mut self.chats,
                &self.terminals,
                &self.workspaces,
                &mut self.layout.tab_order,
            );
        }

        let mut selection_updated = false;

        if (added_chats || added_terminals)
            && self.sel.workspace_id.as_ref() == Some(&restored.workspace_id)
            && self.sel.chat_id.is_none()
            && self.sel.terminal_id.is_none()
            && let Some(target) = resolve_fallback_active_target(
                Some(&restored.workspace_id),
                &self.workspaces,
                &self.bot_home_workspaces,
                &self.layout.tab_order,
                &self.chats,
                &self.terminals,
            )
            && target.workspace_id() == &restored.workspace_id
            && !matches!(target, FallbackActiveTarget::Workspace(_))
        {
            self.activate_selection(
                target.into(),
                false,
                UnreadClear::None,
                Some(PersistLayout::Selection),
                cx,
            );

            selection_updated = true;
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

        self.notify_if(!changes.is_empty(), changes, cx);
    }

    pub(super) fn select_fallback_after_workspace_removal(&mut self) {
        self.apply_fallback_selection(None, UnreadClear::None, None);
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
        let removed_term_ids: Vec<TerminalId> = self
            .terminals
            .iter()
            .filter(|t| &t.workspace_id == workspace_id)
            .map(|t| t.id.clone())
            .collect();

        if let Some(registry) = self.runtime.terminal_registry() {
            for id in &removed_term_ids {
                registry.remove_and_shutdown(id);
            }
        }

        let deleted_chats: Vec<(ChatId, bool)> = self
            .chats
            .iter()
            .filter(|c| &c.workspace_id == workspace_id)
            .map(|c| (c.chat_id.clone(), c.persisted))
            .collect();

        let removed_ws = self
            .workspaces
            .iter()
            .position(|ws| &ws.id == workspace_id)
            .map(|idx| self.workspaces.remove(idx));

        match mode {
            WorkspaceRemovalMode::DeleteWithData => {
                self.removed_workspaces.retain(|ws| &ws.id != workspace_id);
                let ids = deleted_chats.iter().map(|(id, _)| id.clone()).collect();
                self.runtime.delete_workspace(workspace_id, ids, cx);
            }
            WorkspaceRemovalMode::RemoveOnly => {
                let now = now_ms();

                if let Some(mut ws) = removed_ws {
                    ws.pinned = false;
                    ws.temporary = false;
                    ws.updated_at_ms = now;
                    self.removed_workspaces.retain(|e| e.id != ws.id);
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
        self.layout.tab_order.remove(workspace_id);
        self.cfg
            .mcp_servers
            .retain(|s| s.workspace_id.as_ref() != Some(workspace_id));
        self.cfg.trusts.retain(|r| &r.workspace_id != workspace_id);
        self.chats.retain(|c| &c.workspace_id != workspace_id);
        self.terminals.retain(|t| &t.workspace_id != workspace_id);

        for (chat_id, persisted) in &deleted_chats {
            if !persisted {
                self.runtime.discard_unpersisted_chat(chat_id, cx);
            } else if mode == WorkspaceRemovalMode::DeleteWithData {
                self.runtime.cancel_pending_draft_write(chat_id);
            }

            self.teardown_chat_shell_state(chat_id, ChatTeardown::DeleteKeepDrawers, cx);
        }

        for id in &removed_term_ids {
            self.sel.nav.remove_terminal(id);
        }

        self.sel.nav.remove_workspace(workspace_id);

        if self.sel.workspace_id.as_ref() == Some(workspace_id) {
            self.select_fallback_after_workspace_removal();
        }

        self.persist_active_selection(PersistLayout::WithSidebar);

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

        if self.workspaces[src_idx].pinned == pinned
            || (pinned && self.workspaces[src_idx].temporary)
        {
            return Ok(false);
        }

        let now = now_ms();
        let mut ws = self.workspaces.remove(src_idx);
        ws.pinned = pinned;
        ws.updated_at_ms = now;

        let insert_idx = self.workspaces.iter().take_while(|ws| ws.pinned).count();
        self.workspaces.insert(insert_idx, ws);
        let ordered_ids: Vec<WorkspaceId> =
            self.workspaces.iter().map(|ws| ws.id.clone()).collect();
        let ws_id = workspace_id.clone();
        self.runtime.db_write_detached(move |db| {
            let _ = db.set_workspace_pinned(&ws_id, pinned, now)?;
            db.reorder_workspaces(&ordered_ids)
        });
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
        self.runtime
            .db_write_detached(move |db| db.reorder_workspaces(&ordered_ids));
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
        self.sel.surface = target.surface;

        if let Some(ws_id) = target.workspace_id
            && self.workspace_by_id(&ws_id).is_some()
        {
            self.sel.workspace_id = Some(ws_id);
        }

        self.sel.terminal_id = target.terminal_id.filter(|id| {
            self.terminals
                .iter()
                .any(|t| &t.id == id && t.is_workspace_tab())
        });

        self.sel.chat_id = if self.sel.terminal_id.is_some() {
            None
        } else {
            target.chat_id.filter(|id| self.has_open_chat(id))
        };

        if let Some(chat_id) = &self.sel.chat_id {
            self.sel.last_evicted_chat = self.sel.bg_views.touch(chat_id.clone());
            self.clear_foreground_chat_unread(cx);
        }

        self.persist_active_selection(PersistLayout::Selection);
        self.notify_changed(StateChange::FEED.union(StateChange::LAYOUT), cx);
    }

    fn current_nav_target(&self) -> NavTarget {
        NavTarget {
            surface: self.sel.surface,
            workspace_id: self.sel.workspace_id.clone(),
            chat_id: self.sel.chat_id.clone(),
            terminal_id: self.sel.terminal_id.clone(),
        }
    }

    fn persist_preferences(&self, patch: AppPreferencesPatch) {
        self.runtime.patch_app_state(Some(patch), None);
    }

    fn persist_desktop_ui(&self, patch: DesktopUiStatePatch) {
        self.runtime.patch_app_state(None, Some(patch));
    }

    pub(super) fn notify_right_panel_only(&mut self, cx: &mut Context<Self>) {
        bump(&mut self.revs.right_panel);
        self.notify_if_visible(cx);
    }

    pub(super) fn notify_if(&mut self, changed: bool, change: StateChange, cx: &mut Context<Self>) {
        if changed {
            self.notify_changed(change, cx);
        }
    }

    fn notify_changed(&mut self, change: StateChange, cx: &mut Context<Self>) {
        self.revs.bump(change);
        self.notify_if_visible(cx);
    }

    fn notify_if_visible(&self, cx: &mut Context<Self>) {
        if self.host.visible {
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fmt::Debug;
    use std::fs;
    use std::future::Future;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::Error;
    use gpui::{App, AppContext as _, Entity, Subscription, TestAppContext, WindowAppearance};
    use gpui_tokio::{Tokio, init as init_tokio};
    use nmd_base::id::{
        BotAutomationId, BotId, BotItemId, ChatId, ExternalChatId, ProviderId, TranscriptItemId,
        WorkspaceId,
    };
    use nmd_protocol::bot::{
        BotAutomationRecord, BotAutomationSchedule, BotAutomationTargetMode,
        BotAutomationsSnapshot, BotCatalogSnapshot, BotItemRecord, BotItemStatus, BotItemsSnapshot,
        BotRecord, BotSessionMeta, BotSessionMode, BotSummary,
    };
    use nmd_protocol::chat::{ChatBackendMeta, ChatPhase, TranscriptItem, UserMessageItem};
    use nmd_protocol::provider::{
        DiscoveredProviderModel, ProviderStatus, ProviderStatusSnapshot, ProviderType,
    };
    use nmd_protocol::quota::{
        ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus, QuotaDisplayMode,
        QuotaWindow, QuotaWindowType,
    };
    use nmd_protocol::token_usage::{TokenUsageSnapshot, TokenUsageStatus, TokenUsageTotals};
    use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
    use nmd_storage::provider::ProviderApiConfig;
    use nmd_storage::records::{ChatRecord, WorkspaceConfig};
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    use nmd_ui::init as init_ui;
    use serde_json::json;
    use tempfile::TempDir;

    use super::{AppState, AuxTabId, ChatSummary, ProviderModelNotice};
    use crate::app_runtime::AppRuntime;

    fn open_test_store(cx: &mut TestAppContext) -> (TempDir, AppRuntime, Entity<AppState>) {
        let dir = TempDir::new().expect("temp dir");
        let bridge = AppRuntime::open_in_memory(dir.path()).expect("open in-memory bridge");
        let hydrated = bridge.hydrate_initial_state().expect("hydrate state");
        let store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, WindowAppearance::Dark, cx))
        });

        (dir, bridge, store)
    }

    fn count_notifies<T: 'static>(
        cx: &mut TestAppContext,
        entity: &Entity<T>,
    ) -> (Rc<Cell<usize>>, Subscription) {
        let count = Rc::new(Cell::new(0usize));
        let counter = Rc::clone(&count);
        let sub = cx.update(|cx| cx.observe(entity, move |_, _| counter.set(counter.get() + 1)));

        (count, sub)
    }

    fn core_revs(s: &AppState) -> (u64, u64, u64, u64) {
        (
            s.data_revision(),
            s.settings_revision(),
            s.chats_catalog_revision(),
            s.feed_revision(),
        )
    }

    fn sample_quota(provider_id: ProviderId, used_percent: f64) -> ProviderQuotaSnapshot {
        ProviderQuotaSnapshot {
            provider_id,
            provider_type: ProviderType::Claude,
            status: ProviderQuotaStatus::Ok,
            source: Some(ProviderQuotaSource::Sdk),
            plan_type: Some("max".into()),
            email: None,
            windows: vec![QuotaWindow {
                id: "five_hour".into(),
                window_type: QuotaWindowType::Session,
                label: "Session".into(),
                label_i18n_key: None,
                group: None,
                group_description: None,
                used_percent,
                resets_at_ms: None,
                window_duration_mins: Some(300),
            }],
            extra_usage: None,
            checked_at_ms: 1_750_000_000_000,
            updated_at_ms: Some(1_750_000_000_000),
            unavailable_reason: None,
            error: None,
            retry_at_ms: None,
        }
    }

    fn sample_model(slug: &str, name: &str) -> DiscoveredProviderModel {
        DiscoveredProviderModel {
            slug: slug.into(),
            name: name.into(),
            description: None,
            is_default: Some(true),
            options: None,
        }
    }

    fn sample_ws(
        id: WorkspaceId,
        name: &str,
        root_path: String,
        workspace_type: WorkspaceType,
        bot_id: Option<BotId>,
    ) -> WorkspaceConfig {
        WorkspaceConfig {
            id,
            name: name.into(),
            root_path,
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: None,
            workspace_type,
            bot_id,
            temporary: false,
            pinned: false,
            created_at_ms: 100,
            updated_at_ms: 100,
        }
    }

    fn sample_chat(
        chat_id: ChatId,
        workspace_id: WorkspaceId,
        cwd: String,
        title: &str,
        provider_id: Option<ProviderId>,
        backend_meta: ChatBackendMeta,
    ) -> ChatRecord {
        ChatRecord {
            external_chat_id: ExternalChatId::from(format!("local-{}", chat_id.as_str())),
            chat_id,
            workspace_id,
            provider_id,
            provider_type: ProviderType::Claude,
            cwd,
            title: title.into(),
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
            backend_meta,
            created_at_ms: 200,
            updated_at_ms: 200,
            last_activity_at_ms: Some(200),
            archived_at_ms: None,
        }
    }

    async fn wait_for(
        cx: &mut TestAppContext,
        attempts: usize,
        mut cond: impl FnMut(&mut TestAppContext) -> bool,
    ) {
        for _ in 0..attempts {
            cx.run_until_parked();

            if cond(cx) {
                return;
            }

            cx.background_executor
                .timer(Duration::from_millis(10))
                .await;
        }
    }

    async fn run_tokio<T: Send + 'static, E: Debug + Send + 'static>(
        cx: &mut TestAppContext,
        fut: impl Future<Output = Result<T, E>> + Send + 'static,
    ) -> T {
        cx.update(|cx| Tokio::spawn(cx, fut))
            .await
            .expect("tokio join")
            .expect("tokio task ok")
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
        let (ws_root_str, nested_str) = (
            ws_root.to_string_lossy().into_owned(),
            nested_dir.to_string_lossy().into_owned(),
        );

        let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
        let initial = bridge.rehydrate_state_for_test().await.expect("hydrate");
        let store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), initial, WindowAppearance::Dark, cx))
        });

        let (workspace, term) = store.update(cx, |s, cx| {
            let ws = s
                .add_workspace(ws_root_str, Some("Repo".into()), cx)
                .expect("add workspace");
            let term = s
                .create_terminal_tab(Some(ws.id.clone()), None, None, cx)
                .expect("create terminal");
            s.update_terminal_osc_meta(&term.id, None, Some(nested_str.clone()), cx);
            assert_eq!(
                s.terminal_by_id(&term.id).map(|t| t.cwd.as_str()),
                Some(nested_str.as_str())
            );
            assert!(s.pending.term_meta.is_empty());

            (ws, term)
        });

        let term_id = term.id.clone();

        bridge.db_write_detached(move |db| {
            db.update_terminal_meta(
                &term_id,
                "shell",
                "file:///C:/projects/demo",
                "pwsh",
                super::now_ms(),
            )
        });

        let rehydrated = bridge.rehydrate_state_for_test().await.expect("rehydrate");
        let rehydrated_store = cx.update(|cx| {
            cx.new(|cx| AppState::hydrate(bridge.clone(), rehydrated, WindowAppearance::Dark, cx))
        });

        rehydrated_store.read_with(cx, |s, _| {
            assert_eq!(
                s.terminal_by_id(&term.id).expect("terminal").cwd,
                workspace.root_path
            );
        });
    }

    #[gpui::test]
    async fn reselecting_provider_preserves_dormant_chat_options(cx: &mut TestAppContext) {
        let (dir, bridge, store) = open_test_store(cx);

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
                let revs = (s.chats_catalog_revision(), s.feed_revision());
                assert!(!s.switch_chat_provider(id, &chat.provider_id, cx).unwrap());
                assert_eq!(s.chats[0], before);
                assert_eq!((s.chats_catalog_revision(), s.feed_revision()), revs);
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
        let (dir, _bridge, store) = open_test_store(cx);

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

            let before = core_revs(s);
            let mut same = ws.clone();
            same.name = " Repo ".into();
            same.updated_at_ms = 0;
            same.additional_dirs = vec![ws.root_path.clone(), " ".into()];

            assert_eq!(s.update_workspace(same, cx).unwrap(), ws);
            s.rename_chat(&chat.chat_id, None, cx).unwrap();
            s.rename_terminal(&term.id, Some(" "), cx).unwrap();
            assert_eq!(core_revs(s), before);

            s.rename_chat(&chat.chat_id, Some("Auto title"), cx)
                .unwrap();
            let record = s.chats[0].to_local_chat_record();
            assert_eq!(record.custom_title.as_deref(), Some("Auto title"));
            assert!(ChatSummary::from(record).has_custom_title);
            s.rename_terminal(&term.id, Some("Console"), cx).unwrap();
            let pinned = core_revs(s);
            assert_ne!(pinned, before);

            s.rename_chat(&chat.chat_id, Some(" Auto\n title "), cx)
                .unwrap();
            s.rename_terminal(&term.id, Some(" Console "), cx).unwrap();
            assert_eq!(core_revs(s), pinned);
            s.rename_chat(&chat.chat_id, None, cx).unwrap();
            s.rename_terminal(&term.id, None, cx).unwrap();
            assert!(!s.chats[0].has_custom_title);
            assert_eq!(s.chats[0].title, "Auto title");
            assert!(s.terminals[0].custom_title.is_none());
            assert_ne!(core_revs(s), pinned);
        });
    }

    #[gpui::test]
    async fn quota_updates_advance_only_quota_revision_and_deduplicate(cx: &mut TestAppContext) {
        let (_dir, _bridge, store) = open_test_store(cx);
        let (app_notifies, _sub) = count_notifies(cx, &store);
        let quota_store = store.read_with(cx, |s, _| s.quota_store().clone());
        let (base_core, base_quota) = store.read_with(cx, |s, app| {
            (core_revs(s), s.quota_store().read(app).revision())
        });

        let snap = sample_quota(ProviderId::from("claude-code"), 40.0);
        quota_store.update(cx, |q, cx| {
            q.apply_quotas(vec![snap.clone()], cx);
            q.apply_quotas(vec![snap], cx);
        });

        let rev_after = store.read_with(cx, |s, app| {
            assert_eq!(core_revs(s), base_core);
            assert_eq!(s.quota_store().read(app).revision(), base_quota + 1);
            s.quota_store().read(app).revision()
        });

        assert_eq!(
            app_notifies.get(),
            0,
            "quota update must not notify AppState"
        );

        store.update(cx, |s, cx| {
            s.update_prefs(|p| p.quota_display_mode = Some(QuotaDisplayMode::Used), cx);
        });

        store.read_with(cx, |s, app| {
            let quota = s.quota_store().read(app);
            assert_eq!(quota.display_mode(), QuotaDisplayMode::Used);
            assert_eq!(quota.revision(), rev_after + 1);
            assert_eq!(
                (s.data_revision(), s.settings_revision()),
                (base_core.0, base_core.1)
            );
        });

        assert_eq!(app_notifies.get(), 0);
    }

    #[gpui::test]
    async fn saving_custom_endpoint_clears_provider_subscription_quota(cx: &mut TestAppContext) {
        cx.background_executor.allow_parking();
        cx.update(init_tokio);
        let (_dir, _bridge, store) = open_test_store(cx);

        let mut claude = store.read_with(cx, |s, _| {
            s.providers()
                .iter()
                .find(|p| p.ty() == ProviderType::Claude)
                .cloned()
                .expect("claude builtin provider")
        });
        let claude_id = claude.id.clone();
        let quota_store = store.read_with(cx, |s, _| s.quota_store().clone());

        quota_store.update(cx, |q, cx| {
            q.apply_quotas(vec![sample_quota(claude_id.clone(), 35.0)], cx);
        });
        assert!(quota_store.read_with(cx, |q, _| q.quotas().contains_key(&claude_id)));

        claude
            .options
            .set_custom_api(Some(ProviderApiConfig::with_plaintext_key(
                "https://proxy.example.com",
                "sk-custom",
            )));

        store
            .update(cx, |s, cx| s.save_provider(claude, cx))
            .await
            .expect("save provider");
        assert!(!quota_store.read_with(cx, |q, _| q.quotas().contains_key(&claude_id)));

        let rev_before = quota_store.read_with(cx, |q, _| q.revision());
        store.update(cx, |s, cx| {
            s.refresh_provider_quotas(Some(claude_id), true, cx);
        });

        store.read_with(cx, |s, app| {
            let q = s.quota_store().read(app);
            assert_eq!(q.revision(), rev_before);
            assert!(!q.is_refreshing_all(s.providers()));
        });
    }

    #[gpui::test]
    async fn token_usage_updates_advance_only_token_usage_revision_and_deduplicate(
        cx: &mut TestAppContext,
    ) {
        let (_dir, _bridge, store) = open_test_store(cx);
        let (app_notifies, _sub) = count_notifies(cx, &store);
        let usage_store = store.read_with(cx, |s, _| s.token_usage_store().clone());

        let (base_core, base_quota, base_token) = store.read_with(cx, |s, app| {
            (
                core_revs(s),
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

        usage_store.update(cx, |u, cx| {
            u.apply_snapshot(snap.clone(), cx);
            u.apply_snapshot(snap, cx);
        });

        store.read_with(cx, |s, app| {
            let usage = s.token_usage_store().read(app);
            assert_eq!(core_revs(s), base_core);
            assert_eq!(s.quota_store().read(app).revision(), base_quota);
            assert_eq!(usage.revision(), base_token + 1);
            assert_eq!(usage.snapshot().totals.total_tokens, 42_000);
        });

        assert_eq!(app_notifies.get(), 0);
    }

    #[gpui::test]
    async fn right_panel_isolates_revisions_and_supports_hide_reopen_delete_promote(
        cx: &mut TestAppContext,
    ) {
        cx.background_executor.allow_parking();
        cx.update(init_tokio);
        let (dir, bridge, store) = open_test_store(cx);

        let main_chat = store
            .update(cx, |s, cx| {
                let ws = s.add_workspace(dir.path().to_string_lossy().into_owned(), None, cx)?;
                let chat = s.create_chat(Some(ws.id), None, None, cx)?;
                s.ensure_chat_persisted(&chat.chat_id);
                Ok::<_, Error>(chat)
            })
            .expect("create main chat");

        bridge
            .seed_transcript_for_test(
                &main_chat.chat_id,
                vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
                    id: TranscriptItemId::from("u1"),
                    turn: 1,
                    text: "Explain the right sidebar architecture".into(),
                    attachments: Vec::new(),
                    references: None,
                    async_question_replies: None,
                    created_at_ms: 1_000,
                }))],
            )
            .await
            .expect("seed transcript");

        let (base_core, base_right, base_width) = store.update(cx, |s, cx| {
            let base = (
                core_revs(s),
                s.right_panel_revision(),
                s.right_panel_width_revision(),
            );

            s.toggle_right_panel(&main_chat.chat_id, cx);
            assert!(s.is_right_panel_open(&main_chat.chat_id));
            assert_eq!(core_revs(s), base.0);
            assert_eq!(s.right_panel_revision(), base.1 + 1);

            base
        });

        let s1 = store
            .update(cx, |s, cx| s.create_side_chat(&main_chat.chat_id, None, cx))
            .await
            .expect("create s1");

        let s2 = store
            .update(cx, |s, cx| {
                s.create_side_chat(&main_chat.chat_id, Some("Second side".into()), cx)
            })
            .await
            .expect("create s2");

        store.update(cx, |s, cx| {
            let id = &main_chat.chat_id;
            assert_eq!(s.chats().len(), 1);
            assert_eq!(
                (s.data_revision(), s.chats_catalog_revision()),
                (base_core.0, base_core.2)
            );
            assert!(s.right_panel_revision() > base_right + 1);

            let panel = s.right_panel_state(id);
            assert_eq!((panel.open_tabs.len(), panel.side_chats.len()), (2, 2));
            assert_eq!(
                panel.active_tab,
                Some(AuxTabId::SideChat(s2.chat_id.clone()))
            );

            // Ratio drags advance only right_panel_width_revision and deduplicate.
            s.set_right_panel_ratio_live(0.68, cx);
            assert_eq!(s.data_revision(), base_core.0);
            assert_eq!(s.right_panel_width_revision(), base_width + 1);
            assert!((s.right_panel_sizing().ratio().expect("ratio") - 0.68).abs() < 0.001);
            s.set_right_panel_ratio_live(0.68, cx);
            assert_eq!(s.right_panel_width_revision(), base_width + 1);

            // Maximize/restore isolates to right_panel_revision and resets on close.
            let rev_before_max = s.right_panel_revision();
            s.toggle_right_panel_maximized(id, cx);
            assert!(s.is_right_panel_maximized(id));
            assert_eq!(core_revs(s), base_core);
            assert_eq!(s.right_panel_revision(), rev_before_max + 1);

            s.set_right_panel_open(id, false, cx);
            assert!(!s.is_right_panel_open(id) && !s.is_right_panel_maximized(id));

            s.set_right_panel_maximized(id, true, cx);
            assert!(s.is_right_panel_open(id) && s.is_right_panel_maximized(id));

            s.toggle_right_panel_maximized(id, cx);
            assert!(s.is_right_panel_open(id) && !s.is_right_panel_maximized(id));

            // Runtime status updates deduplicate and stay off data_revision.
            s.update_side_chat_runtime_state(
                id,
                &s1.chat_id,
                Some(ChatPhase::Prompting),
                Some("First question".into()),
                Some(2_000),
                cx,
            );

            let rev_after_status = s.right_panel_revision();
            assert_eq!(s.data_revision(), base_core.0);

            let entry = s
                .right_panel_state(id)
                .side_chat(&s1.chat_id)
                .cloned()
                .expect("s1");

            assert_eq!(
                (entry.phase, entry.title.as_str()),
                (ChatPhase::Prompting, "First question")
            );

            s.update_side_chat_runtime_state(
                id,
                &s1.chat_id,
                Some(ChatPhase::Prompting),
                Some("First question".into()),
                Some(2_000),
                cx,
            );

            assert_eq!(s.right_panel_revision(), rev_after_status);

            // Close (hide), reopen, and delete s1.
            s.close_right_panel_tab(id, &AuxTabId::SideChat(s1.chat_id.clone()), cx);
            let panel = s.right_panel_state(id);
            assert_eq!((panel.open_tabs.len(), panel.side_chats.len()), (1, 2));
            assert_eq!(panel.hidden_side_chats().len(), 1);
            assert_eq!(panel.hidden_side_chats()[0].chat_id, s1.chat_id);

            s.open_side_chat_tab(id, &s1.chat_id, cx);
            let panel = s.right_panel_state(id);
            assert_eq!(
                (panel.open_tabs.len(), panel.hidden_side_chats().len()),
                (2, 0)
            );
            assert_eq!(
                panel.active_tab,
                Some(AuxTabId::SideChat(s1.chat_id.clone()))
            );

            s.delete_side_chat(id, &s1.chat_id, cx);
            let panel = s.right_panel_state(id);
            assert_eq!((panel.open_tabs.len(), panel.side_chats.len()), (1, 1));
            assert!(panel.side_chat(&s1.chat_id).is_none());
            assert_eq!(
                panel.active_tab,
                Some(AuxTabId::SideChat(s2.chat_id.clone()))
            );
        });

        let promoted = store
            .update(cx, |s, cx| {
                s.promote_side_chat(&main_chat.chat_id, &s2.chat_id, cx)
            })
            .await
            .expect("promote");
        assert_eq!(promoted.chat_id, s2.chat_id);
        assert_eq!(promoted.parent_chat_id.as_ref(), Some(&main_chat.chat_id));

        store.read_with(cx, |s, _| {
            assert_eq!(s.chats().len(), 2);
            assert_eq!(s.active_chat_id(), Some(&s2.chat_id));
            let panel = s.right_panel_state(&main_chat.chat_id);
            assert!(panel.open_tabs.is_empty() && panel.side_chats.is_empty());
        });
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    #[gpui::test]
    async fn startup_lightweight_font_probe_resolves_defaults_without_full_catalog_scan(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            init_ui(cx, WindowAppearance::Light);
            super::probe_platform_default_fonts_async(cx);
        });
        cx.run_until_parked();

        cx.read(|cx| {
            let defaults = cx
                .try_global::<super::PlatformFontDefaults>()
                .expect("PlatformFontDefaults global");

            assert!(defaults.resolved);
            assert!(
                super::DEFAULT_UI_FONT_CANDIDATES
                    .contains(&defaults.default_ui_font_family.as_ref())
            );
            assert!(
                super::DEFAULT_MONO_FONT_CANDIDATES
                    .contains(&defaults.default_mono_font_family.as_ref())
            );
            #[cfg(target_os = "windows")]
            assert!(defaults.windows_caption_font.is_some());

            let (catalog, loading) = super::system_font_catalog_snapshot(cx);
            assert!(catalog.is_none() && !loading);
        });
    }

    #[gpui::test]
    async fn provider_status_probes_isolate_revisions_and_skip_empty_or_unchanged_updates(
        cx: &mut TestAppContext,
    ) {
        let (_dir, _bridge, store) = open_test_store(cx);
        let (notify_count, _sub) = count_notifies(cx, &store);
        let provider_id = store.read_with(cx, |s, _| s.providers()[0].id.clone());

        let snapshot_revs = |s: &AppState, app: &App| {
            (
                s.data_revision(),
                s.settings_revision(),
                s.providers_revision(),
                s.provider_health_store().read(app).status_revision(),
            )
        };
        let base = store.read_with(cx, snapshot_revs);

        store.update(cx, |s, cx| s.apply_provider_statuses(Vec::new(), cx));
        assert_eq!(notify_count.get(), 0);

        let first_snap = ProviderStatusSnapshot {
            provider_id,
            installed: true,
            status: ProviderStatus::Ready,
            version: Some("1.0.0".into()),
            resolved_path: Some("/bin/cli".into()),
            error: None,
            checked_at_ms: 1000,
            discovered_models: Some(vec![sample_model("model-a", "Model A")]),
        };

        store.update(cx, |s, cx| s.apply_provider_status(first_snap.clone(), cx));
        let after_first = store.read_with(cx, snapshot_revs);
        assert_eq!(
            after_first,
            (base.0 + 1, base.1 + 1, base.2 + 1, base.3 + 1)
        );

        let count_before_dup = notify_count.get();
        store.update(cx, |s, cx| s.apply_provider_status(first_snap.clone(), cx));
        assert_eq!(notify_count.get(), count_before_dup);

        let reprobe = ProviderStatusSnapshot {
            checked_at_ms: 2000,
            ..first_snap
        };
        store.update(cx, |s, cx| s.apply_provider_statuses(vec![reprobe], cx));

        assert_eq!(
            store.read_with(cx, snapshot_revs),
            (
                after_first.0,
                after_first.1,
                after_first.2,
                after_first.3 + 1
            )
        );
        assert_eq!(notify_count.get(), count_before_dup);
    }

    #[gpui::test]
    async fn provider_models_refreshing_is_isolated_from_data_and_settings_revisions(
        cx: &mut TestAppContext,
    ) {
        let (_dir, _bridge, store) = open_test_store(cx);
        let provider_id = store.read_with(cx, |s, _| s.providers()[0].id.clone());

        let snapshot_revs = |s: &AppState, app: &App| {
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

        store.update(cx, |s, cx| {
            s.set_provider_models_refreshing(provider_id.clone(), true, cx);
        });
        let after_start = store.read_with(cx, snapshot_revs);
        assert_eq!(after_start, (base.0, base.1, base.2, base.3 + 1, base.4));

        store.update(cx, |s, cx| {
            s.complete_provider_models_refresh(
                provider_id.clone(),
                None,
                Some(ProviderModelNotice::FetchError("network error".into())),
                cx,
            );
        });

        let after_empty = store.read_with(cx, snapshot_revs);

        assert_eq!(
            after_empty,
            (
                after_start.0,
                after_start.1,
                after_start.2,
                after_start.3 + 1,
                after_start.4 + 1
            )
        );

        store.update(cx, |s, cx| {
            s.set_provider_models_refreshing(provider_id.clone(), true, cx);
        });
        let before_models = store.read_with(cx, snapshot_revs);

        store.update(cx, |s, cx| {
            s.complete_provider_models_refresh(
                provider_id,
                Some(vec![sample_model("model-next", "Model Next")]),
                None,
                cx,
            );
        });

        assert_eq!(
            store.read_with(cx, snapshot_revs),
            (
                before_models.0 + 1,
                before_models.1 + 1,
                before_models.2 + 1,
                before_models.3 + 1,
                before_models.4 + 1,
            )
        );
    }

    #[gpui::test]
    async fn repo_script_trust_refresh_and_revoke_skip_unchanged_notifications(
        cx: &mut TestAppContext,
    ) {
        cx.background_executor.allow_parking();
        let (dir, bridge, store) = open_test_store(cx);
        let ws = store.update(cx, |s, cx| {
            s.add_workspace(dir.path().to_string_lossy().into_owned(), None, cx)
                .unwrap()
        });
        let (notify_count, _sub) = count_notifies(cx, &store);
        let base_rev = store.read_with(cx, |s, _| s.settings_revision());

        store.update(cx, |s, cx| s.refresh_repo_script_trusts(cx));
        bridge.flush_db().await;
        cx.run_until_parked();

        assert_eq!(
            (
                notify_count.get(),
                store.read_with(cx, |s, _| s.settings_revision())
            ),
            (0, base_rev)
        );

        let revoked = store.update(cx, |s, cx| s.revoke_workspace_trust(&ws.id, cx).unwrap());
        assert!(!revoked);
        assert_eq!(
            (
                notify_count.get(),
                store.read_with(cx, |s, _| s.settings_revision())
            ),
            (0, base_rev)
        );
    }

    #[gpui::test]
    async fn select_workspace_skips_redundant_notify_and_temporary_promotion_still_notifies(
        cx: &mut TestAppContext,
    ) {
        let (dir, _bridge, store) = open_test_store(cx);
        let ws_path = dir.path().to_string_lossy().into_owned();
        let temp_ws = store.update(cx, |s, cx| {
            s.add_workspace_with_mode(ws_path.clone(), None, true, cx)
                .unwrap()
        });
        let (notify_count, _sub) = count_notifies(cx, &store);
        let revs =
            |s: &AppState, _: &App| (s.data_revision(), s.settings_revision(), s.feed_revision());
        let base = store.read_with(cx, revs);

        store.update(cx, |s, cx| s.select_workspace(&temp_ws.id, cx));
        assert_eq!((notify_count.get(), store.read_with(cx, revs)), (0, base));

        let promoted = store.update(cx, |s, cx| {
            s.add_workspace(ws_path.clone(), None, cx).unwrap()
        });
        assert!(!promoted.temporary);
        assert_eq!(
            (notify_count.get(), store.read_with(cx, revs)),
            (1, (base.0 + 1, base.1 + 1, base.2 + 1))
        );

        store.update(cx, |s, cx| s.add_workspace(ws_path, None, cx).unwrap());
        assert_eq!(notify_count.get(), 1);
    }

    #[gpui::test]
    async fn bot_snapshots_are_isolated_from_shell_revisions_and_deduplicate_noop_updates(
        cx: &mut TestAppContext,
    ) {
        cx.background_executor.allow_parking();
        cx.update(init_tokio);
        let (dir, _bridge, store) = open_test_store(cx);

        let bot_id = BotId::from("bot-iso-1");
        let bot_ws_id = WorkspaceId::from("ws-bot-iso-1");

        let bot_home = sample_ws(
            bot_ws_id.clone(),
            "Research Bot",
            dir.path()
                .join("bots/research")
                .to_string_lossy()
                .into_owned(),
            WorkspaceType::BotHome,
            Some(bot_id.clone()),
        );
        store.update(cx, |s, cx| s.upsert_bot_home_workspace(bot_home, cx));

        let (notify_count, _sub) = count_notifies(cx, &store);

        let (items_store, auto_store) = store.read_with(cx, |s, _| {
            (
                s.bot_items_store().clone(),
                s.bot_automations_store().clone(),
            )
        });
        let (items_notifies, _isub) = count_notifies(cx, &items_store);
        let (auto_notifies, _asub) = count_notifies(cx, &auto_store);

        let (base_core, base_bots, base_items, base_auto) = store.read_with(cx, |s, app| {
            (
                core_revs(s),
                s.bots_revision(),
                s.bot_items_store().read(app).revision(),
                s.bot_automations_store().read(app).revision(),
            )
        });

        let catalog = Arc::new(BotCatalogSnapshot {
            bots: vec![BotSummary {
                bot: BotRecord {
                    id: bot_id.clone(),
                    name: "Research Bot".into(),
                    slug: "research-bot".into(),
                    workspace_id: bot_ws_id.clone(),
                    provider_id: ProviderId::from("claude"),
                    model_override: None,
                    thought_level_override: None,
                    permission_mode: None,
                    avatar_emoji: Some("🤖".into()),
                    avatar_color: None,
                    home_chat_id: None,
                    first_run: false,
                    paused: false,
                    sort_order: 0,
                    config: json!({}),
                    created_at_ms: 100,
                    updated_at_ms: 100,
                },
                specialty_preview: Some("Deep research".into()),
                needs_you_count: 1,
                active_run_count: 0,
            }],
        });

        let items = Arc::new(BotItemsSnapshot {
            items: vec![BotItemRecord {
                id: BotItemId::from("item-1"),
                bot_id: bot_id.clone(),
                number: 1,
                origin_chat_id: None,
                title: "Confirm deployment target".into(),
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

        let automations = Arc::new(BotAutomationsSnapshot {
            automations: vec![BotAutomationRecord {
                id: BotAutomationId::from("auto-1"),
                bot_id: bot_id.clone(),
                name: "Morning brief".into(),
                prompt: "Summarize updates".into(),
                schedule: BotAutomationSchedule::Daily { hour: 9, minute: 0 },
                timezone: None,
                target_mode: BotAutomationTargetMode::NewChat,
                precheck: None,
                pipeline: None,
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

        for _ in 0..2 {
            store.update(cx, |s, cx| s.apply_bot_catalog(Arc::clone(&catalog), cx));
            items_store.update(cx, |s, cx| {
                s.apply_snapshot(Arc::clone(&items), cx);
            });
            auto_store.update(cx, |s, cx| {
                s.apply_snapshot(Arc::clone(&automations), cx);
            });
        }

        assert_eq!(
            (
                notify_count.get(),
                items_notifies.get(),
                auto_notifies.get()
            ),
            (1, 1, 1)
        );

        store.read_with(cx, |s, app| {
            assert_eq!(core_revs(s), base_core);
            assert_eq!(s.bots_revision(), base_bots + 1);
            assert_eq!(s.bot_items_store().read(app).revision(), base_items + 1);
            assert_eq!(
                s.bot_automations_store().read(app).revision(),
                base_auto + 1
            );
        });

        let bot_chat_id = ChatId::from("bot-chat-1");

        let bot_chat = sample_chat(
            bot_chat_id.clone(),
            bot_ws_id.clone(),
            dir.path().to_string_lossy().into_owned(),
            "Research Bot",
            Some(ProviderId::from("claude")),
            ChatBackendMeta {
                bot_session: Some(BotSessionMeta {
                    bot_id: bot_id.clone(),
                    mode: BotSessionMode::Normal,
                    is_home_chat: true,
                    is_worker_session: false,
                    automation_id: None,
                    automation_run_id: None,
                }),
                ..ChatBackendMeta::default()
            },
        );

        store.update(cx, |s, cx| {
            s.upsert_bot_chat_summary(bot_chat, true, false, cx);

            assert!(
                !s.sidebar_slice()
                    .chats
                    .iter()
                    .any(|c| c.chat_id == bot_chat_id)
            );
            assert_eq!(s.active_workspace().map(|ws| &ws.id), Some(&bot_ws_id));
            assert_eq!(s.bot_chats(&bot_id).len(), 1);

            let before = (
                s.data_revision(),
                s.bots_revision(),
                s.right_panel_revision(),
            );

            s.toggle_right_panel(&bot_chat_id, cx);
            let panel = s.right_panel_state(&bot_chat_id);
            assert!(panel.open);
            assert_eq!(panel.active_tab, Some(AuxTabId::BotPanel(bot_id)));
            assert_eq!(
                (
                    s.data_revision(),
                    s.bots_revision(),
                    s.right_panel_revision()
                ),
                (before.0, before.1, before.2 + 1)
            );
        });
    }

    #[gpui::test]
    async fn host_events_reconcile_external_workspace_and_chat_mutations_idempotently(
        cx: &mut TestAppContext,
    ) {
        cx.background_executor.allow_parking();
        cx.update(init_tokio);
        let (dir, bridge, store) = open_test_store(cx);

        let store_weak = store.downgrade();

        cx.update(|cx| {
            bridge.boot_async_runtime(cx, move |outcome, async_cx| {
                let _ = store_weak.update(async_cx, |s, cx| s.mark_runtime_ready(outcome, cx));
            });
        });

        wait_for(cx, 80, |cx| store.read_with(cx, |s, _| s.runtime_ready())).await;
        assert!(store.read_with(cx, |s, _| s.runtime_ready()));

        let rt = bridge.chat_runtime().expect("chat runtime ready");
        let ws_id = WorkspaceId::from("ws-remote-sync");

        let ws = sample_ws(
            ws_id.clone(),
            "Remote Project",
            dir.path().to_string_lossy().into_owned(),
            WorkspaceType::Standard,
            None,
        );

        let rt_ws = Arc::clone(&rt);
        run_tokio(cx, async move { rt_ws.upsert_workspace(&ws, None).await }).await;
        wait_for(cx, 40, |cx| {
            store.read_with(cx, |s, _| s.workspaces().iter().any(|w| w.id == ws_id))
        })
        .await;
        assert!(store.read_with(cx, |s, _| s.workspaces().iter().any(|w| w.id == ws_id)));

        let chat_id = ChatId::from("chat-remote-sync");

        let chat = sample_chat(
            chat_id.clone(),
            ws_id,
            dir.path().to_string_lossy().into_owned(),
            "Remote Created",
            None,
            ChatBackendMeta::default(),
        );

        let rt_chat = Arc::clone(&rt);
        run_tokio(cx, async move { rt_chat.persist_local_chat(&chat).await }).await;
        wait_for(cx, 40, |cx| {
            store.read_with(cx, |s, _| s.chats().iter().any(|c| c.chat_id == chat_id))
        })
        .await;
        assert!(store.read_with(cx, |s, _| s.chats().iter().any(|c| c.chat_id == chat_id)));

        let del_id = chat_id.clone();
        run_tokio(cx, async move { rt.delete_chat(&del_id).await }).await;
        wait_for(cx, 40, |cx| {
            store.read_with(cx, |s, _| !s.chats().iter().any(|c| c.chat_id == chat_id))
        })
        .await;
        assert!(store.read_with(cx, |s, _| !s.chats().iter().any(|c| c.chat_id == chat_id)));
    }

    #[gpui::test]
    async fn host_summary_changed_none_preserves_unpersisted_chat_while_closed_removes_tab(
        cx: &mut TestAppContext,
    ) {
        use nmd_chat::host_events::HostEvent;
        use tokio::time::sleep;

        cx.background_executor.allow_parking();
        cx.update(init_tokio);
        let (dir, bridge, store) = open_test_store(cx);
        let rt = Arc::clone(bridge.chat_runtime_ref());

        let (ws_id, sibling, reset_chat) = store.update(cx, |s, cx| {
            let ws = s
                .add_workspace(dir.path().to_string_lossy().into_owned(), None, cx)
                .unwrap();
            let sibling = s
                .create_chat(Some(ws.id.clone()), None, Some("Sibling".into()), cx)
                .unwrap();
            let initial = s
                .create_chat(Some(ws.id.clone()), None, Some("Initial".into()), cx)
                .unwrap();
            let reset = s.reset_chat(&initial.chat_id, cx).unwrap();
            s.rename_chat(&reset.chat_id, Some("Renamed Unpersisted"), cx)
                .unwrap();

            (ws.id, sibling, reset)
        });

        // Simulate `ChatSummaryChanged` arriving before the reset chat has any SQLite row.
        store.update(cx, |s, cx| {
            s.handle_host_event(
                HostEvent::ChatSummaryChanged {
                    chat_id: reset_chat.chat_id.clone(),
                },
                cx,
            );
        });

        let rt_flush = Arc::clone(&rt);

        run_tokio(cx, async move {
            rt_flush.db().flush().await?;
            sleep(Duration::from_millis(25)).await;
            Ok::<_, anyhow::Error>(())
        })
        .await;

        cx.run_until_parked();

        store.read_with(cx, |s, _| {
            assert_eq!(s.active_chat_id(), Some(&reset_chat.chat_id));

            let active = s
                .chats()
                .iter()
                .find(|c| c.chat_id == reset_chat.chat_id)
                .expect("unpersisted chat must stay open after ChatSummaryChanged(None)");

            assert_eq!(active.title, "Renamed Unpersisted");
            assert!(!active.persisted);
        });

        // A persisted chat whose SQLite lifecycle becomes Closed must still be removed on
        // `ChatSummaryChanged`.
        store.update(cx, |s, _| {
            assert!(s.ensure_chat_persisted(&sibling.chat_id));
        });

        let sibling_id = sibling.chat_id.clone();
        let rt_close = Arc::clone(&rt);

        let closed = run_tokio(cx, async move {
            rt_close.db().flush().await?;
            rt_close
                .db()
                .write(move |db| db.close_chat_tab(&sibling_id, 1_000))
                .await
        })
        .await;
        assert!(closed.is_some(), "persisted sibling chat must close in DB");

        store.update(cx, |s, cx| {
            s.handle_host_event(
                HostEvent::ChatSummaryChanged {
                    chat_id: sibling.chat_id.clone(),
                },
                cx,
            );
        });

        for _ in 0..40 {
            cx.run_until_parked();

            if store.read_with(cx, |s, _| {
                !s.chats().iter().any(|c| c.chat_id == sibling.chat_id)
            }) {
                break;
            }

            run_tokio(cx, async {
                sleep(Duration::from_millis(10)).await;
                Ok::<_, anyhow::Error>(())
            })
            .await;
        }

        store.read_with(cx, |s, _| {
            assert!(s.workspaces().iter().any(|w| w.id == ws_id));
            assert!(!s.chats().iter().any(|c| c.chat_id == sibling.chat_id));
            assert_eq!(s.active_chat_id(), Some(&reset_chat.chat_id));
        });
    }

    #[gpui::test]
    async fn host_events_deduplicate_turn_notifications_and_ignore_cancelled(
        cx: &mut TestAppContext,
    ) {
        use std::cell::RefCell;

        use nmd_chat::host_events::{HostAttentionEvent, HostAttentionType, HostEvent};
        use nmd_protocol::chat::TurnOutcome;
        use nmd_storage::preferences::AppPreferencesPatch;

        use crate::notifications::{DesktopNotification, DesktopNotificationType};

        let (dir, _bridge, store) = open_test_store(cx);
        let captured = Rc::new(RefCell::new(Vec::<DesktopNotification>::new()));
        let sink = Rc::clone(&captured);

        let (ws_id, bg_chat, fg_chat) = store.update(cx, |s, cx| {
            s.set_notification_sink_for_test(Some(Rc::new(move |note| {
                sink.borrow_mut().push(note);
            })));

            s.patch_preferences(
                AppPreferencesPatch {
                    notify_on_turn_complete: Some(true),
                    notify_on_approval: Some(true),
                    ..AppPreferencesPatch::default()
                },
                cx,
            );

            let ws = s
                .add_workspace(dir.path().to_string_lossy().into_owned(), None, cx)
                .unwrap();
            let bg = s
                .create_chat(Some(ws.id.clone()), None, Some("Bg Chat".into()), cx)
                .unwrap();
            let fg = s
                .create_chat(Some(ws.id.clone()), None, Some("Fg Chat".into()), cx)
                .unwrap();

            (ws.id, bg, fg)
        });

        // Paired Attention(TurnFinished) + TurnSettled(Completed) must emit exactly once.
        store.update(cx, |s, cx| {
            s.handle_host_event(
                HostEvent::Attention(Box::new(HostAttentionEvent {
                    chat_id: bg_chat.chat_id.clone(),
                    workspace_id: ws_id.clone(),
                    chat_title: "Bg Chat".into(),
                    ty: HostAttentionType::TurnFinished,
                    title: "Bg Chat".into(),
                    body: "Done!".into(),
                    at_ms: 100,
                })),
                cx,
            );

            s.handle_host_event(
                HostEvent::TurnSettled {
                    chat_id: bg_chat.chat_id.clone(),
                    workspace_id: ws_id.clone(),
                    outcome: TurnOutcome::Completed,
                    assistant_text: "Done!".into(),
                    correlation_id: None,
                },
                cx,
            );

            // Cancelled turn on foreground or background must never mark unread or notify.
            s.mark_chat_read(&bg_chat.chat_id, cx);

            s.handle_host_event(
                HostEvent::TurnSettled {
                    chat_id: bg_chat.chat_id.clone(),
                    workspace_id: ws_id.clone(),
                    outcome: TurnOutcome::Cancelled,
                    assistant_text: String::new(),
                    correlation_id: None,
                },
                cx,
            );

            // Foreground turn completion stays silent and read.
            s.handle_host_event(
                HostEvent::Attention(Box::new(HostAttentionEvent {
                    chat_id: fg_chat.chat_id.clone(),
                    workspace_id: ws_id.clone(),
                    chat_title: "Fg Chat".into(),
                    ty: HostAttentionType::TurnFinished,
                    title: "Fg Chat".into(),
                    body: "Silent".into(),
                    at_ms: 101,
                })),
                cx,
            );
        });

        let notes = captured.borrow();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].ty, DesktopNotificationType::TurnComplete);
        assert_eq!(notes[0].chat_id.as_ref(), Some(&bg_chat.chat_id));
        assert_eq!(notes[0].body, "Done!");
        drop(notes);

        store.read_with(cx, |s, _| {
            assert!(!s.chat_ref(&bg_chat.chat_id).unwrap().activity.has_unread);
            assert!(!s.chat_ref(&fg_chat.chat_id).unwrap().activity.has_unread);
        });

        // Standalone TurnSettled(Completed) without preceding Attention marks unread and notifies.
        store.update(cx, |s, cx| {
            s.handle_host_event(
                HostEvent::TurnSettled {
                    chat_id: bg_chat.chat_id.clone(),
                    workspace_id: ws_id,
                    outcome: TurnOutcome::Completed,
                    assistant_text: "Remote turn reply".into(),
                    correlation_id: None,
                },
                cx,
            );
        });

        assert_eq!(captured.borrow().len(), 2);
        assert_eq!(captured.borrow()[1].body, "Remote turn reply");
        store.read_with(cx, |s, _| {
            assert!(s.chat_ref(&bg_chat.chat_id).unwrap().activity.has_unread);
        });
    }

    #[gpui::test]
    async fn feed_visible_chats_and_badges_match_sidebar_and_exclude_bots(cx: &mut TestAppContext) {
        use nmd_app_core::FeedBadgeCounts;

        use super::ChatActivitySummary;

        let (dir, _bridge, store) = open_test_store(cx);

        store.update(cx, |s, cx| {
            let ws = s
                .add_workspace(dir.path().to_string_lossy().into_owned(), None, cx)
                .unwrap();
            let c_needs = s
                .create_chat(Some(ws.id.clone()), None, Some("Needs".into()), cx)
                .unwrap();
            let c_work = s
                .create_chat(Some(ws.id.clone()), None, Some("Working".into()), cx)
                .unwrap();
            let c_unread = s
                .create_chat(Some(ws.id), None, Some("Unread".into()), cx)
                .unwrap();

            s.update_chat_phase(&c_needs.chat_id, ChatPhase::AwaitingPermission, cx);
            s.chat_mut(&c_needs.chat_id).unwrap().activity.has_unread = true;

            s.update_chat_phase(&c_work.chat_id, ChatPhase::Prompting, cx);
            s.chat_mut(&c_work.chat_id).unwrap().activity.has_unread = true;

            s.sync_chat_activity(
                &c_unread.chat_id,
                ChatActivitySummary {
                    has_unread: true,
                    ..ChatActivitySummary::default()
                },
                cx,
            );

            let bot_id = BotId::from("bot-feed-filter");
            let bot_ws_id = WorkspaceId::from("ws-bot-feed-filter");

            s.upsert_bot_home_workspace(
                sample_ws(
                    bot_ws_id.clone(),
                    "Bot",
                    dir.path().join("bot").to_string_lossy().into_owned(),
                    WorkspaceType::BotHome,
                    Some(bot_id.clone()),
                ),
                cx,
            );

            let bot_chat = sample_chat(
                ChatId::from("bot-chat-hidden"),
                bot_ws_id,
                dir.path().to_string_lossy().into_owned(),
                "Bot Chat",
                Some(ProviderId::from("claude")),
                ChatBackendMeta {
                    bot_session: Some(BotSessionMeta {
                        bot_id,
                        mode: BotSessionMode::Normal,
                        is_home_chat: true,
                        is_worker_session: false,
                        automation_id: None,
                        automation_run_id: None,
                    }),
                    ..ChatBackendMeta::default()
                },
            );
            s.upsert_bot_chat_summary(bot_chat, false, false, cx);
            s.chat_mut(&ChatId::from("bot-chat-hidden"))
                .unwrap()
                .activity
                .has_unread = true;

            let expected = FeedBadgeCounts {
                needs_you: 1,
                unread: 1,
            };

            assert_eq!(s.feed_badge_counts(), expected);
            assert_eq!(s.sidebar_slice().feed_badges, expected);
            assert_eq!(s.feed_visible_chats().count(), 3);
            assert_eq!(s.sidebar_slice().chats.len(), 3);
        });
    }
}
