use std::collections::{BTreeMap, HashSet};
use std::fs;
#[cfg(windows)]
use std::fs::File;
use std::io::{Cursor, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use gpui::{
    AppContext, Bounds, ClipboardEntry, ClipboardItem, ClipboardString, DisplayId,
    EntityInputHandler, ExternalPaths, Focusable, Image, ImageFormat, Keystroke, Modifiers,
    MouseButton, MouseDownEvent, MouseExitEvent, MouseUpEvent, OperatingSystem, ScrollDelta,
    ScrollEvent, ScrollSource, TestAppContext, TextRenderingMode, TouchPhase, VisualTestContext,
    WindowBounds, WindowVisibility, point, px, size,
};
use gpui_tokio::Tokio;
use image::{ImageBuffer, ImageFormat as RasterImageFormat, Rgba};
use nmd_base::FieldPatch;
use nmd_base::id::{
    ChatId, ExternalChatId, McpServerId, ProviderId, SubagentId, TerminalProfileId, ThemeId,
    ToolCallId, TranscriptItemId, WorkspaceId,
};
use nmd_chat::agent_client::{
    BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent, InitializeOutcome,
    PermissionDecision, PromptOutcome, PromptStopReason, PromptSubmission, QuestionDecision,
    SharedAgentClient, SubagentDelta, ToolCallUpdateData, TranscriptEvent, TurnUsageMetricsSample,
    TurnUsageMetricsScope, UrlDecision,
};
use nmd_chat::drivers::resolve_auth_guidance;
use nmd_chat::error::ChatError;
use nmd_chat::external_sessions::ExternalScanRootsOverride;
use nmd_chat::handoff::FORK_HANDOFF_OPEN_TAG;
use nmd_chat::metrics_tracker::parse_cached_turn_metrics;
use nmd_chat::runtime::AgentClientFactory;
use nmd_chat::test_support::{TestAgentClient, fn_client_factory, simple_client_factory};
use nmd_chat::workspace::{McpImportConflictStrategy, parse_mcp_config_json};
use nmd_chat_ui::{
    ChatViewEvent, CompletionTrigger, MINIMAP_RESTING_MAX_BARS, MergedSlashCommand,
    MessageActionTarget, PreparedRow, clear_mermaid_cache, detect_completion_trigger,
    filter_merged_slash_commands,
};
use nmd_i18n::{ActiveLocale, ResolvedLocale};
use nmd_protocol::chat::{
    AssistantMessageItem, ChatBackendMeta, ChatConfigOption, ChatPatch, ChatPhase, ChatSnapshot,
    ConfigSelectOption, ContextUsage, FileReference, FileReferenceType, PermissionOption,
    PermissionOptionType, PermissionPrompt, PlanStep, PlanStepStatus, QuestionField,
    QuestionFieldType, QuestionOption, QuestionPrompt, QuestionPromptSource, QueuedPromptItem,
    SlashCommand, SubagentOperation, SubagentStatus, SubagentStopOutcome, ToolCallStatus,
    ToolCallType, ToolDiff, ToolDiffChangeType, ToolLocation, TranscriptItem, TurnOutcome,
    TurnStatusItem, UrlPrompt, UserMessageItem, ViewCursor, ViewOp, ViewSlotPatch, ViewSlots,
};
use nmd_protocol::provider::{
    DiscoveredProviderModel, ModelOptionChoice, ModelOptionDescriptor, ProviderType,
};
use nmd_protocol::state::{ChatWidthPreference, FrameRateLimit, UpdateChannel};
use nmd_protocol::terminal::{
    TerminalPreferencesPatch, TerminalProfile, TerminalProfileIcon, TerminalProfileSource,
};
use nmd_protocol::trust::{WorkspaceTrustPolicy, WorkspaceTrustPrepareResult};
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use nmd_storage::Database;
use nmd_storage::mcp::{
    McpManagedLaunch, McpServerConfig, McpServerScope, McpSharedIdleShutdown, McpTransportConfig,
};
use nmd_storage::preferences::{
    BusySubmitBehavior, DEFAULT_STATUS_BAR_ITEMS, FontAntialiasing, LocalePreference,
    StatusBarItemConfig, StatusBarItemId, ThemePreference,
};
use nmd_storage::provider::{
    AcpProviderOptions, AntigravityProviderOptions, ClaudeProviderOptions, CodexProviderOptions,
    DshProviderOptions, PromptCacheTtl, ProviderApiConfig, ProviderConfig, ProviderOptions,
};
use nmd_storage::records::{ChatRecord, WorkspaceConfig};
use nmd_storage::theme::DiffPalettePreference;
use nmd_ui::{
    ActiveTheme, CollapsibleMotion, EditPaste, OverlayMotion, ThemeContrast,
    set_system_font_catalog,
};
#[cfg(not(windows))]
use nmd_updater::InstallError;
#[cfg(windows)]
use nmd_updater::install_zip_package;
use parking_lot::Mutex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio::time::sleep;
#[cfg(windows)]
use zip::ZipWriter;
#[cfg(windows)]
use zip::write::SimpleFileOptions;

use super::INSET_MARGIN;
use super::test_support::{
    click_debug, click_debug_no_park, init_test_app, mount_main_view, mount_main_view_raw,
    pump_until, wait_for_runtime, wait_until,
};
#[cfg(windows)]
use crate::app_identity::{APP_WINDOWS_PACKAGE_LAYOUT, WINDOWS_EXECUTABLE_NAME};
use crate::app_runtime::{AppRuntime, now_ms};
use crate::app_state::{
    ActiveSurface, AppState, AuxTabId, BackgroundViewLru, HIDDEN_PUBLISHER_COALESCE_MS,
    MAX_CACHED_BACKGROUND_VIEWS, RIGHT_PANEL_DEFAULT_RATIO, SIDEBAR_MAX_WIDTH, SIDEBAR_MIN_WIDTH,
    detect_os_system_locale, display_chat_title, format_relative_time,
    next_relative_time_refresh_delay_ms, parse_locale_tag,
};
use crate::menus::build_app_menus;
use crate::shortcuts::{
    ACTION_APP_HIDE, ACTION_CHAT_FOCUS_OR_QUOTE_SIDE, ACTION_CHAT_NEW, ACTION_NAV_BACK,
    ACTION_NAV_OPEN_SETTINGS, ACTION_NAV_QUICK_SEARCH, ACTION_NAV_TOGGLE_RIGHT_SIDEBAR,
    ACTION_WORKSPACE_ADD, ActiveShortcuts, apply_keybindings, find_shortcut_conflicts,
    format_shortcut_for_os, keystroke_to_shortcut_spec, normalize_shortcut_spec,
    resolve_shortcut_for_os, shortcut_display_label,
};
use crate::update::{
    AppUpdateStatus, PRE_DOWNLOAD_REFRESH_MAX_AGE, UpdateErrorType, UpdaterController,
    UpdaterRuntimeConfig,
};
use crate::views::MainView;
use crate::views::composer_view::{
    ComposerEvent, ComposerSessionState, compute_composer_height_with_prompt_state,
    filter_model_options, is_queued_item_expandable,
};
use crate::views::settings_dialog::SettingsSection;
#[cfg(target_os = "windows")]
use crate::window::WINDOWS_CAPTION_BUTTON_WIDTH;
use crate::window::{
    DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, MACOS_TRAFFIC_LIGHT_X, MACOS_TRAFFIC_LIGHT_Y,
    MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH, PersistedWindowBounds, TITLEBAR_HEIGHT,
    main_window_options_with_saved_bounds, resolve_window_bounds,
};

#[gpui::test]
async fn main_view_mounts_switches_surfaces_and_persists_theme_and_locale(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let tokio_ready = view.read_with(visual_cx, |main_view, cx| main_view.tokio_ready(cx));

    assert!(tokio_ready);

    let initial_surface = view.read_with(visual_cx, |main_view, cx| main_view.active_surface(cx));

    assert_eq!(initial_surface, ActiveSurface::Workspace);

    view.update(visual_cx, |main_view, cx| {
        main_view.set_surface(ActiveSurface::Gallery, cx);
        main_view.toggle_quick_appearance(cx);
        main_view.toggle_locale(cx);
    });

    visual_cx.run_until_parked();

    let updated_surface = view.read_with(visual_cx, |main_view, cx| main_view.active_surface(cx));

    assert_eq!(updated_surface, ActiveSurface::Gallery);

    let (is_dark, locale) = visual_cx.update(|_window, cx| (cx.theme().is_dark(), cx.ui_locale()));

    assert!(is_dark);
    assert_eq!(locale, ResolvedLocale::ZhCn);

    // Reopen SQLite from disk and verify preferences survived restart.
    view.read_with(visual_cx, |mv, cx| mv.state().read(cx).runtime().clone())
        .flush_db()
        .await;

    let reopened = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("reopen bridge");
    let hydrated = reopened.hydrate_initial_state().expect("rehydrate");

    assert_eq!(
        hydrated.persisted_app_state.preferences.locale,
        LocalePreference::ZhCn
    );
    assert_eq!(
        hydrated.persisted_app_state.preferences.theme,
        ThemePreference::Dark
    );
}

#[gpui::test]
async fn workspace_chat_lifecycle_persistence_and_nav_history(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let (ws_alpha, chat_1, chat_2, fork_task) = store.update(visual_cx, |store, cx| {
        assert!(!store.providers().is_empty(), "default providers seeded");

        let ws_a = store
            .add_workspace("/tmp/alpha-repo".to_string(), Some("Alpha".to_string()), cx)
            .expect("add alpha workspace");

        let ws_b = store
            .add_workspace("/tmp/beta-repo".to_string(), None, cx)
            .expect("add beta workspace");

        assert_eq!(ws_b.name, "beta-repo");

        let c1 = store
            .create_chat(
                Some(ws_a.id.clone()),
                None,
                Some("First Task".to_string()),
                cx,
            )
            .expect("create chat 1");

        let c2 = store
            .create_chat(
                Some(ws_b.id.clone()),
                None,
                Some("Second Task".to_string()),
                cx,
            )
            .expect("create chat 2");

        store
            .rename_chat(&c1.chat_id, Some("Renamed Alpha Task"), cx)
            .expect("rename chat 1");

        store.ensure_chat_persisted(&c2.chat_id);

        let fork_task = store.fork_chat(&c1.chat_id, cx);

        (ws_a, c1, c2, fork_task)
    });

    let forked = fork_task.await.expect("fork chat 1");

    assert!(forked.title.contains("Renamed Alpha Task"));

    visual_cx.run_until_parked();

    // Back/forward history navigation walks fork -> chat_2 -> chat_1 and forward again.
    store.update(visual_cx, |store, cx| {
        assert_eq!(store.active_chat_id(), Some(&forked.chat_id));
        assert!(store.can_go_back());
        assert!(!store.can_go_forward());

        assert!(store.go_back(cx));
        assert_eq!(store.active_chat_id(), Some(&chat_2.chat_id));
        assert!(store.can_go_forward());

        assert!(store.go_back(cx));
        assert_eq!(store.active_chat_id(), Some(&chat_1.chat_id));
        assert_eq!(
            store.topbar_slice().chat_title.as_deref(),
            Some("Renamed Alpha Task")
        );
        assert_eq!(
            store.topbar_slice().workspace_name.as_deref(),
            Some("Alpha")
        );

        assert!(store.go_forward(cx));
        assert_eq!(store.active_chat_id(), Some(&chat_2.chat_id));
    });

    // Hibernate and resume roundtrip updates state and LRU membership.
    store.update(visual_cx, |store, cx| {
        store.hibernate_chat(&chat_2.chat_id, cx);

        let active = store.active_chat().expect("active chat present");

        assert!(active.hibernated);
        assert!(!store.background_views().contains(&chat_2.chat_id));

        store.resume_chat(&chat_2.chat_id, cx);

        let resumed = store.active_chat().expect("resumed chat present");

        assert!(!resumed.hibernated);
        assert!(store.background_views().contains(&chat_2.chat_id));
    });

    // Sidebar width clamping and persistence.
    store.update(visual_cx, |store, cx| {
        store.set_sidebar_width_live(90.0, cx);

        assert_eq!(store.sidebar_width(), SIDEBAR_MIN_WIDTH);

        store.commit_sidebar_width(900.0, cx);

        assert_eq!(store.sidebar_width(), SIDEBAR_MAX_WIDTH);

        store.commit_sidebar_width(312.0, cx);

        assert_eq!(store.sidebar_width(), 312.0);
    });

    // Delete forked chat and verify persistence on reopen.
    store.update(visual_cx, |store, cx| {
        store.delete_chat(&forked.chat_id, cx).expect("delete fork");

        assert!(
            !store
                .chats()
                .iter()
                .any(|chat| chat.chat_id == forked.chat_id)
        );
    });

    visual_cx.run_until_parked();

    store
        .read_with(visual_cx, |s, _| s.runtime().clone())
        .flush_db()
        .await;

    let reopened = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("reopen bridge");
    let hydrated = reopened.hydrate_initial_state().expect("rehydrate");

    assert_eq!(hydrated.workspaces.len(), 2);
    assert_eq!(hydrated.workspaces[0].id, ws_alpha.id);
    assert_eq!(hydrated.chats.len(), 2);
    assert!(hydrated.chats.iter().any(|chat| {
        chat.chat_id == chat_1.chat_id && chat.effective_title() == "Renamed Alpha Task"
    }));
    assert_eq!(hydrated.persisted_app_state.desktop_ui.sidebar_width, 312);
}

#[gpui::test]
async fn background_chat_phase_update_isolates_topbar_and_active_workspace_view(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let (bg_chat, active_chat) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace("/tmp/iso-repo".to_string(), Some("Iso".to_string()), cx)
            .expect("add workspace");

        let c_bg = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Background".to_string()),
                cx,
            )
            .expect("create bg chat");

        let c_active = store
            .create_chat(Some(ws.id), None, Some("Active".to_string()), cx)
            .expect("create active chat");

        (c_bg, c_active)
    });

    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |store, _| store.active_chat_id().cloned()),
        Some(active_chat.chat_id)
    );

    let (topbar_before, chat_before, composer_before, status_before, sidebar_before) = view
        .read_with(visual_cx, |v, cx| {
            let ws_view = v.workspace_view().read(cx);

            let chat_view = ws_view
                .active_chat_view()
                .expect("active chat pane mounted");

            (
                v.topbar_render_count(cx),
                chat_view.read(cx).render_count(),
                ws_view.composer_view().read(cx).render_count(),
                ws_view.status_bar().read(cx).render_count(),
                v.sidebar_render_count(cx),
            )
        });

    // Mutate only the background chat's status multiple times.
    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::Prompting, cx);
    });

    visual_cx.run_until_parked();

    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::AwaitingPermission, cx);
    });

    visual_cx.run_until_parked();

    let (topbar_after, chat_after, composer_after, status_after, sidebar_after) =
        view.read_with(visual_cx, |v, cx| {
            let ws_view = v.workspace_view().read(cx);

            let chat_view = ws_view
                .active_chat_view()
                .expect("active chat pane mounted");

            (
                v.topbar_render_count(cx),
                chat_view.read(cx).render_count(),
                ws_view.composer_view().read(cx).render_count(),
                ws_view.status_bar().read(cx).render_count(),
                v.sidebar_render_count(cx),
            )
        });

    assert_eq!(
        topbar_after, topbar_before,
        "TopbarView must not rerender on background chat phase changes"
    );
    assert_eq!(
        chat_after, chat_before,
        "Active ChatView must not rerender on background chat phase changes"
    );
    assert_eq!(
        composer_after, composer_before,
        "ComposerView must not rerender on background chat phase changes"
    );
    assert_eq!(
        status_after, status_before,
        "StatusBar must not rerender on background chat phase changes"
    );
    assert!(
        sidebar_after > sidebar_before,
        "SidebarView should update its status dot for background chat phase changes"
    );
}

#[gpui::test]
async fn desktop_notifications_fire_for_background_approval_and_unfocused_turn_complete(
    cx: &mut TestAppContext,
) {
    use crate::notifications::{DesktopNotification, DesktopNotificationType};

    init_test_app(cx);

    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge, cx);

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let captured = Arc::new(Mutex::new(Vec::<DesktopNotification>::new()));
    let sink = Arc::clone(&captured);

    let (bg_chat, active_chat) = store.update(visual_cx, |store, cx| {
        store.set_notification_sink_for_test(Some(Rc::new(move |note| {
            sink.lock().push(note);
        })));

        store.set_window_visible(true, cx);
        store.set_window_active(true, cx);
        store.set_notify_on_approval(true, cx);
        store.set_notify_on_turn_complete(true, cx);

        let ws = store
            .add_workspace(
                "/tmp/notify-ws".to_string(),
                Some("NotifyWS".to_string()),
                cx,
            )
            .expect("add workspace");

        let bg = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Background Job".to_string()),
                cx,
            )
            .expect("create bg chat");

        let active = store
            .create_chat(Some(ws.id), None, Some("Foreground Chat".to_string()), cx)
            .expect("create active chat");

        (bg, active)
    });

    visual_cx.run_until_parked();

    // Foreground active chat in active window must stay silent.
    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&active_chat.chat_id, ChatPhase::Prompting, cx);
        store.update_chat_phase(&active_chat.chat_id, ChatPhase::Ready, cx);
    });

    assert!(captured.lock().is_empty());

    // Background chat waiting for approval must emit ApprovalNeeded.
    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::Prompting, cx);
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::AwaitingPermission, cx);
    });

    {
        let notes = captured.lock();

        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].ty, DesktopNotificationType::ApprovalNeeded);
        assert!(notes[0].body.contains("Background Job"));
    }

    // Active chat finishing while the window is unfocused must emit TurnComplete and mark unread.
    store.update(visual_cx, |store, cx| {
        store.set_window_active(false, cx);
        store.update_chat_phase(&active_chat.chat_id, ChatPhase::Prompting, cx);
        store.update_chat_phase(&active_chat.chat_id, ChatPhase::Ready, cx);
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::Prompting, cx);
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::Ready, cx);
    });

    {
        let notes = captured.lock();

        assert_eq!(notes.len(), 3);
        assert_eq!(notes[1].ty, DesktopNotificationType::TurnComplete);
        assert!(notes[1].body.contains("Foreground Chat"));
        assert_eq!(notes[2].ty, DesktopNotificationType::TurnComplete);
        assert!(notes[2].body.contains("Background Job"));
    }

    let unread_of = |chat_id: &ChatId, cx: &VisualTestContext| {
        store
            .read_with(cx, |store, _| {
                store
                    .chats()
                    .iter()
                    .find(|chat| &chat.chat_id == chat_id)
                    .map(|chat| chat.activity.has_unread)
            })
            .expect("chat exists")
    };

    assert!(unread_of(&active_chat.chat_id, visual_cx));
    assert!(unread_of(&bg_chat.chat_id, visual_cx));

    // Regaining window focus must immediately clear unread on the active foreground tab and
    // notify subscribers, while leaving background tabs unread until selected.
    let notify_count = Arc::new(AtomicUsize::new(0));
    let notify_counter = Arc::clone(&notify_count);

    let _sub = visual_cx.update(|_, cx| {
        cx.observe(&store, move |_, _| {
            notify_counter.fetch_add(1, Ordering::SeqCst);
        })
    });

    store.update(visual_cx, |store, cx| {
        store.set_window_active(true, cx);
    });

    visual_cx.run_until_parked();

    assert!(!unread_of(&active_chat.chat_id, visual_cx));
    assert!(unread_of(&bg_chat.chat_id, visual_cx));
    assert!(notify_count.load(Ordering::SeqCst) >= 1);

    // If the window regains focus while on Feed, the workspace tab stays unread until returning to
    // the Workspace surface.
    store.update(visual_cx, |store, cx| {
        store.set_surface(ActiveSurface::Feed, cx);
        store.set_window_active(false, cx);
        store.update_chat_phase(&active_chat.chat_id, ChatPhase::Prompting, cx);
        store.update_chat_phase(&active_chat.chat_id, ChatPhase::Ready, cx);
        store.set_window_active(true, cx);
    });

    assert!(unread_of(&active_chat.chat_id, visual_cx));

    store.update(visual_cx, |store, cx| {
        store.set_surface(ActiveSurface::Workspace, cx);
    });

    assert!(!unread_of(&active_chat.chat_id, visual_cx));

    // Restoring from minimized must clear unread even if activation precedes visibility.
    store.update(visual_cx, |store, cx| {
        store.set_window_visible(false, cx);
        store.set_window_active(false, cx);
        store.update_chat_phase(&active_chat.chat_id, ChatPhase::Prompting, cx);
        store.update_chat_phase(&active_chat.chat_id, ChatPhase::Ready, cx);
        store.set_window_active(true, cx);
    });

    assert!(unread_of(&active_chat.chat_id, visual_cx));

    store.update(visual_cx, |store, cx| {
        store.set_window_visible(true, cx);
    });

    assert!(!unread_of(&active_chat.chat_id, visual_cx));
}

#[gpui::test]
async fn desktop_notifications_toggle_harness_output_preview_detail(cx: &mut TestAppContext) {
    use crate::app_state::ChatActivitySummary;
    use crate::notifications::{DesktopNotification, DesktopNotificationType};

    init_test_app(cx);

    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge, cx);

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let captured = Arc::new(Mutex::new(Vec::<DesktopNotification>::new()));
    let sink = Arc::clone(&captured);

    let bg_chat = store.update(visual_cx, |store, cx| {
        assert!(
            store.preferences().notify_show_output_preview,
            "notify_show_output_preview must default to true"
        );

        store.set_notification_sink_for_test(Some(Rc::new(move |note| {
            sink.lock().push(note);
        })));

        store.set_window_visible(true, cx);
        store.set_window_active(true, cx);
        store.set_notify_on_approval(true, cx);
        store.set_notify_on_turn_complete(true, cx);

        let ws = store
            .add_workspace(
                "/tmp/notify-preview-ws".to_string(),
                Some("PreviewWS".to_string()),
                cx,
            )
            .expect("add workspace");

        let bg = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Refactor Task".to_string()),
                cx,
            )
            .expect("create bg chat");

        let _active = store
            .create_chat(Some(ws.id), None, Some("Foreground".to_string()), cx)
            .expect("create active chat");

        bg
    });

    // With notify_show_output_preview enabled (default), notifications show Harness output details.
    store.update(visual_cx, |store, cx| {
        store.sync_chat_activity(
            &bg_chat.chat_id,
            ChatActivitySummary {
                latest_preview: Some("OK, all checks passed.".to_string()),
                pending_blocker_title: Some("Run cargo test".to_string()),
                ..ChatActivitySummary::default()
            },
            cx,
        );

        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::Prompting, cx);
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::AwaitingPermission, cx);
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::Ready, cx);
    });

    {
        let notes = captured.lock();

        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].ty, DesktopNotificationType::ApprovalNeeded);
        assert!(notes[0].title.contains("Refactor Task"));
        assert_eq!(notes[0].body, "Run cargo test");
        assert_eq!(notes[1].ty, DesktopNotificationType::TurnComplete);
        assert!(notes[1].title.contains("Refactor Task"));
        assert_eq!(notes[1].body, "OK, all checks passed.");
    }

    captured.lock().clear();

    // Disabling notify_show_output_preview hides Harness output and uses generic localized text.
    store.update(visual_cx, |store, cx| {
        store.set_notify_show_output_preview(false, cx);
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::Prompting, cx);
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::AwaitingPermission, cx);
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::Ready, cx);
    });

    {
        let notes = captured.lock();

        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].ty, DesktopNotificationType::ApprovalNeeded);
        assert!(!notes[0].body.contains("Run cargo test"));
        assert!(notes[0].body.contains("Refactor Task"));
        assert_eq!(notes[1].ty, DesktopNotificationType::TurnComplete);
        assert!(!notes[1].body.contains("OK, all checks passed."));
        assert!(notes[1].body.contains("Refactor Task"));
    }
}

#[test]
fn background_view_lru_evicts_oldest_beyond_capacity() {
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

#[gpui::test]
fn main_window_options_use_expected_geometry(cx: &mut TestAppContext) {
    let options = cx.read(|cx| main_window_options_with_saved_bounds(None, cx));
    let min_size = options.window_min_size.expect("min size configured");
    let titlebar = options.titlebar.expect("titlebar configured");

    let bounds = options
        .window_bounds
        .expect("window bounds configured")
        .get_bounds();

    assert_eq!(f32::from(bounds.size.width), DEFAULT_WINDOW_WIDTH);
    assert_eq!(f32::from(bounds.size.height), DEFAULT_WINDOW_HEIGHT);
    assert_eq!(f32::from(min_size.width), MIN_WINDOW_WIDTH);
    assert_eq!(f32::from(min_size.height), MIN_WINDOW_HEIGHT);
    assert_eq!(
        titlebar.appears_transparent,
        cfg!(any(target_os = "macos", target_os = "windows"))
    );

    if cfg!(target_os = "macos") {
        let traffic_light = titlebar
            .traffic_light_position
            .expect("traffic light position configured on macOS");

        assert_eq!(f32::from(traffic_light.x), MACOS_TRAFFIC_LIGHT_X);
        assert_eq!(f32::from(traffic_light.y), MACOS_TRAFFIC_LIGHT_Y);
    } else {
        assert!(titlebar.traffic_light_position.is_none());
    }
}

#[gpui::test]
async fn quick_search_dialog_renders_centered_filters_and_selects_match(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays, quick_search) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.state().clone(),
            main_view.overlays().clone(),
            main_view.quick_search().clone(),
        )
    });

    let (chat_alpha, _chat_beta) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/search-repo".to_string(),
                Some("SearchRepo".to_string()),
                cx,
            )
            .expect("add workspace");

        let c1 = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Refactor Renderer".to_string()),
                cx,
            )
            .expect("create alpha chat");

        let c2 = store
            .create_chat(Some(ws.id), None, Some("Audit Storage".to_string()), cx)
            .expect("create beta chat");

        store.ensure_chat_persisted(&c1.chat_id);
        store.ensure_chat_persisted(&c2.chat_id);

        (c1, c2)
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_quick_search(cx);
    });

    visual_cx.run_until_parked();

    let modal_bounds = visual_cx
        .debug_bounds("modal-card:quick-search-modal")
        .expect("quick search modal should render");

    assert!(
        f32::from(modal_bounds.size.width) >= 500.0,
        "quick search modal must render at full width, got {modal_bounds:?}"
    );
    assert!(
        f32::from(modal_bounds.origin.x) > 100.0,
        "quick search modal must be centered, got {modal_bounds:?}"
    );

    let search_task = quick_search.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Renderer", window, cx)
    });

    search_task.await;

    quick_search.update_in(visual_cx, |dialog, _window, cx| {
        assert_eq!(dialog.match_count(cx), 1);

        dialog.activate_selected(cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |store, _| store.active_chat_id().cloned()),
        Some(chat_alpha.chat_id)
    );
    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_quick_search_open()));
    assert!(overlays.read_with(visual_cx, |overlays, _| overlays.is_quick_search_mounted()));

    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(50));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "unmounted SettingsDialog must not leave pending animation frames"
    );

    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_quick_search_mounted()));
}

#[gpui::test]
async fn quick_search_dialog_searches_transcript_content_filters_and_reopens_archived(
    cx: &mut TestAppContext,
) {
    use nmd_base::id::TranscriptItemId;
    use nmd_protocol::chat::{AssistantMessageItem, UserMessageItem};
    use nmd_storage::records::GlobalSearchScope;

    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (store, overlays, quick_search) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.state().clone(),
            main_view.overlays().clone(),
            main_view.quick_search().clone(),
        )
    });

    let (_chat_open, chat_archived) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/global-search-repo".to_string(),
                Some("NiuMaDev".to_string()),
                cx,
            )
            .expect("add workspace");

        let c_open = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("GPUI UI Review".to_string()),
                cx,
            )
            .expect("create open chat");

        let c_archived = store
            .create_chat(Some(ws.id), None, Some("iOS App 检查".to_string()), cx)
            .expect("create archived chat");

        store
            .archive_chat(&c_archived.chat_id, cx)
            .expect("archive second chat");

        (c_open, c_archived)
    });

    {
        let db = bridge.db_for_test();
        let archived_id = chat_archived.chat_id.clone();

        db.write(move |db| {
            db.append_transcript_items(
                &archived_id,
                0,
                &[
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("u-arch-1"),
                        turn: 1,
                        text: "修复 macOS 测试编译警告".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 2_001,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("a-arch-1"),
                        turn: 1,
                        text: "UniFFI 核心 + SwiftUI + TestFlight 打包脚本验证通过。".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: false,
                        created_at_ms: 2_002,
                    })),
                ],
            )
        })
        .await
        .expect("seed archived transcript");
    }

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_quick_search(cx);
    });

    visual_cx.run_until_parked();

    // 1. Substring content match ("test" hits "TestFlight" inside archived chat) with highlight ranges
    let search_task = quick_search.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("test", window, cx)
    });

    search_task.await;

    quick_search.update_in(visual_cx, |dialog, _window, cx| {
        assert_eq!(dialog.match_count(cx), 1);

        let hit = &dialog.response_for_test().conversations[0];

        assert_eq!(hit.chat_id, chat_archived.chat_id);
        assert_eq!(hit.lifecycle, ChatLifecycle::Archived);
        assert_eq!(
            hit.matched_item_id,
            Some(TranscriptItemId::from("a-arch-1"))
        );

        let snippet = hit.snippet.as_ref().expect("content snippet");

        assert!(!snippet.match_ranges.is_empty());
        assert_eq!(&snippet.text[snippet.match_ranges[0].clone()], "Test");
    });

    // 2. Two-character Chinese content query ("修复") matches the user message
    let search_task = quick_search.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("修复", window, cx)
    });

    search_task.await;

    quick_search.update_in(visual_cx, |dialog, _window, cx| {
        assert_eq!(dialog.match_count(cx), 1);
        assert_eq!(
            dialog.response_for_test().conversations[0].matched_item_id,
            Some(TranscriptItemId::from("u-arch-1"))
        );
    });

    // 3. Filtering out archived or enabling titles_only excludes the archived content hit
    let search_task = quick_search.update_in(visual_cx, |dialog, _window, cx| {
        dialog.set_filters_for_test(true, false, false, false, cx)
    });

    search_task.await;

    assert_eq!(
        quick_search.read_with(visual_cx, |dialog, cx| dialog.match_count(cx)),
        0
    );

    let search_task = quick_search.update_in(visual_cx, |dialog, _window, cx| {
        dialog.set_filters_for_test(true, true, true, false, cx)
    });

    search_task.await;

    assert_eq!(
        quick_search.read_with(visual_cx, |dialog, cx| dialog.match_count(cx)),
        0
    );

    let search_task = quick_search.update_in(visual_cx, |dialog, _window, cx| {
        dialog.set_filters_for_test(true, true, false, false, cx)
    });

    search_task.await;

    assert_eq!(
        quick_search.read_with(visual_cx, |dialog, cx| dialog.match_count(cx)),
        1
    );

    // 4. Switching scope to Workspaces searches workspaces instead of conversations
    quick_search
        .update_in(visual_cx, |dialog, _window, cx| {
            dialog.set_scope_for_test(GlobalSearchScope::Workspaces, cx)
        })
        .await;

    let search_task = quick_search.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("NiuMaDev", window, cx)
    });

    search_task.await;

    quick_search.read_with(visual_cx, |dialog, _| {
        assert_eq!(dialog.response_for_test().workspaces.len(), 1);
        assert!(dialog.response_for_test().conversations.is_empty());
    });

    quick_search
        .update_in(visual_cx, |dialog, _window, cx| {
            dialog.set_scope_for_test(GlobalSearchScope::Conversations, cx)
        })
        .await;

    let search_task = quick_search.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("TestFlight", window, cx)
    });

    search_task.await;

    quick_search.update_in(visual_cx, |dialog, _window, cx| {
        assert_eq!(dialog.match_count(cx), 1);

        // Activating the archived hit reopens it and switches active chat
        dialog.activate_selected(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |store, _| store.active_chat_id().cloned())
                == Some(chat_archived.chat_id.clone())
        })
        .await,
        "activating archived search hit should reopen it and switch active chat"
    );

    assert_eq!(
        store.read_with(visual_cx, |store, _| store.active_chat_id().cloned()),
        Some(chat_archived.chat_id)
    );
    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_quick_search_open()));
}

#[gpui::test]
async fn find_in_chat_shortcut_opens_find_bar_and_loads_earlier_history_matches(
    cx: &mut TestAppContext,
) {
    use nmd_base::id::{ChatId, ExternalChatId, TranscriptItemId, WorkspaceId};
    use nmd_protocol::chat::{AssistantMessageItem, UserMessageItem};
    use nmd_storage::records::ChatRecord;

    use crate::shortcuts::FindInChat;

    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    // Seed workspace, chat, and 120 transcript items before mounting MainView so the initial
    // 100-item tail window leaves seq 0..20 unloaded in SQLite.
    let ws_id = WorkspaceId::from("ws-find-chat");
    let chat_id = ChatId::from("chat-find-long");

    {
        let db = bridge.db_for_test();
        let ws_id = ws_id.clone();
        let chat_id = chat_id.clone();

        db.write(move |db| {
            db.upsert_workspace(
                &WorkspaceConfig {
                    id: ws_id.clone(),
                    name: "FindRepo".to_string(),
                    root_path: "/tmp/find-chat-repo".to_string(),
                    additional_dirs: Vec::new(),
                    trust_policy: None,
                    default_provider_id: None,
                    workspace_type: WorkspaceType::Standard,
                    bot_id: None,
                    temporary: false,
                    pinned: false,
                    created_at_ms: 1_000,
                    updated_at_ms: 1_000,
                },
                None,
            )?;

            db.upsert_chat(&ChatRecord {
                chat_id: chat_id.clone(),
                workspace_id: ws_id,
                provider_id: None,
                provider_type: ProviderType::Claude,
                external_chat_id: ExternalChatId::from("ext-find-long"),
                cwd: "/tmp/find-chat-repo".to_string(),
                title: "Long Find Chat".to_string(),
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
                backend_meta: Default::default(),
                created_at_ms: 1_000,
                updated_at_ms: 2_000,
                last_activity_at_ms: Some(2_000),
                archived_at_ms: None,
            })?;

            let mut items = Vec::with_capacity(120);

            for seq in 0..120u32 {
                let id = TranscriptItemId::from(format!("item-{seq}"));
                let turn = (seq / 2) + 1;

                let text = if seq == 5 {
                    "Early needle_marker_alpha inside unloaded history".to_string()
                } else if seq == 115 {
                    "Recent needle_marker_alpha inside loaded tail".to_string()
                } else {
                    format!("Regular transcript filler message #{seq}")
                };

                if seq % 2 == 0 {
                    items.push(TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id,
                        turn,
                        text,
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1_000 + u64::from(seq),
                    })));
                } else {
                    items.push(TranscriptItem::AssistantMessage(Box::new(
                        AssistantMessageItem {
                            id,
                            turn,
                            text,
                            images: None,
                            async_questions: None,
                            streaming: false,
                            created_at_ms: 1_000 + u64::from(seq),
                        },
                    )));
                }
            }

            db.append_transcript_items(&chat_id, 0, &items)
        })
        .await
        .expect("seed long transcript");
    }

    bridge
        .refresh_initial_hydration_for_test()
        .await
        .expect("refresh initial hydration");

    let (view, visual_cx) = mount_main_view(bridge, cx);
    let workspace_view = view.read_with(visual_cx, |mv, _| mv.workspace_view().clone());

    assert!(
        pump_until(visual_cx, |vcx| {
            workspace_view
                .read_with(vcx, |ws, _| ws.active_chat_view_for_test())
                .is_some_and(|pane| pane.read_with(vcx, |p, _| p.items().len() == 100))
        })
        .await,
        "initial 100-item transcript tail should hydrate before find-in-chat"
    );

    visual_cx.update(|window, cx| {
        window.dispatch_action(Box::new(FindInChat), cx);
    });

    visual_cx.run_until_parked();

    let pane = workspace_view
        .read_with(visual_cx, |ws, _| ws.active_chat_view_for_test())
        .expect("active chat view");

    assert!(pane.read_with(visual_cx, |pane, _| pane.is_find_open()));

    pane.update(visual_cx, |pane, cx| {
        pane.set_find_query("needle_marker_alpha", cx);
    });

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(100));

    assert!(
        pump_until(visual_cx, |vcx| {
            pane.read_with(vcx, |pane, _| pane.find_earlier_match_count() == 1)
        })
        .await,
        "earlier unloaded SQLite match count should arrive"
    );

    // 1 match in the loaded tail + 1 earlier match reported from SQLite unloaded history.
    assert_eq!(
        pane.read_with(visual_cx, |pane, _| pane.find_match_count()),
        1
    );
    assert_eq!(
        pane.read_with(visual_cx, |pane, _| pane.find_earlier_match_count()),
        1
    );

    // Moving backwards from match 0 automatically loads the earlier page containing seq 5.
    pane.update(visual_cx, |pane, cx| {
        pane.find_prev(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            pane.read_with(vcx, |pane, _| pane.find_match_count() == 2)
        })
        .await,
        "find_prev should load earlier history page containing seq 5"
    );

    assert_eq!(
        pane.read_with(visual_cx, |pane, _| pane.find_match_count()),
        2
    );
    assert_eq!(
        pane.read_with(visual_cx, |pane, _| pane.find_earlier_match_count()),
        0
    );
    assert_eq!(
        pane.read_with(visual_cx, |pane, _| pane.find_active_index()),
        Some(0)
    );
}

#[gpui::test]
async fn sidebar_toggle_animates_width_smoothly_and_respects_reduce_motion(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let open_width = f32::from(
        visual_cx
            .debug_bounds("main-sidebar-animated-wrapper")
            .expect("sidebar wrapper bounds")
            .size
            .width,
    );

    assert!(open_width >= SIDEBAR_MIN_WIDTH);

    store.update(visual_cx, |store, cx| {
        store.toggle_sidebar(cx);
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(50));

    let frame_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        frame_callbacks > 0,
        "sidebar toggle spring should schedule animation frames"
    );

    let mid_width = f32::from(
        visual_cx
            .debug_bounds("main-sidebar-animated-wrapper")
            .expect("mid-collapse sidebar bounds")
            .size
            .width,
    );

    assert!(
        mid_width > 5.0 && mid_width < open_width - 5.0,
        "sidebar width should animate smoothly mid-collapse, got {mid_width} (from {open_width})"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(600));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let settled_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        settled_callbacks, 0,
        "settled sidebar spring must not schedule idle frames"
    );

    let closed_width = f32::from(
        visual_cx
            .debug_bounds("main-sidebar-animated-wrapper")
            .expect("collapsed sidebar bounds")
            .size
            .width,
    );

    assert!(
        closed_width <= 0.5,
        "sidebar width should settle to 0px, got {closed_width}"
    );

    // With reduce_motion enabled, reopening snaps immediately without waiting on frames.
    store.update(visual_cx, |store, cx| {
        store.set_reduce_motion(true, cx);
        store.toggle_sidebar(cx);
    });

    visual_cx.run_until_parked();

    let reduced_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        reduced_callbacks, 0,
        "reduce_motion must skip sidebar animation frames"
    );

    let snapped_width = f32::from(
        visual_cx
            .debug_bounds("main-sidebar-animated-wrapper")
            .expect("reopened sidebar bounds")
            .size
            .width,
    );

    assert!(
        (snapped_width - open_width).abs() < 1.0,
        "reduce_motion should snap sidebar immediately back to {open_width}, got {snapped_width}"
    );
}

#[gpui::test]
async fn settings_dialog_opens_as_modal_and_persists_preferences(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays, settings_dialog) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.state().clone(),
            main_view.overlays().clone(),
            main_view.settings_dialog().clone(),
        )
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });

    visual_cx.run_until_parked();

    // Opening Settings as a modal must not replace the workspace surface or pollute nav history.
    assert_eq!(
        view.read_with(visual_cx, |main_view, cx| main_view.active_surface(cx)),
        ActiveSurface::Workspace
    );
    assert!(!store.read_with(visual_cx, |store, _| store.can_go_back()));

    let modal_bounds = visual_cx
        .debug_bounds("modal-card:settings-modal")
        .expect("settings modal card should render");

    assert!(
        f32::from(modal_bounds.size.width) >= 740.0,
        "settings modal should render at full two-column width, got {modal_bounds:?}"
    );
    assert!(
        f32::from(modal_bounds.size.height) >= 520.0,
        "settings modal should render at full modal height, got {modal_bounds:?}"
    );
    assert!(
        visual_cx
            .debug_bounds("settings-codex-merge-skills")
            .is_some(),
        "Codex slash skill merge toggle should render under General"
    );

    settings_dialog.update(visual_cx, |dialog, cx| {
        dialog.set_section_for_test(SettingsSection::Appearance, cx);
    });

    visual_cx.run_until_parked();

    let accent_row_bounds = visual_cx
        .debug_bounds("settings-accent-row")
        .expect("accent row should render in Appearance");

    let accent_select_bounds = visual_cx
        .debug_bounds("settings-accent-select")
        .expect("accent color dropdown should render in Appearance");

    assert!(
        f32::from(accent_row_bounds.size.height) <= 96.0,
        "accent row must stay compact without vertical label collapse, got {accent_row_bounds:?}"
    );
    assert!(
        accent_select_bounds.origin.x >= modal_bounds.origin.x
            && accent_select_bounds.origin.x + accent_select_bounds.size.width
                <= modal_bounds.origin.x + modal_bounds.size.width,
        "accent dropdown must fit inside modal card width: select={accent_select_bounds:?}, modal={modal_bounds:?}"
    );

    let select_y_before = f32::from(accent_select_bounds.origin.y);

    store.update(visual_cx, |store, cx| {
        store.set_accent_color(Some("#8B5CF6"), cx);
    });

    visual_cx.run_until_parked();

    let select_y_after = f32::from(
        visual_cx
            .debug_bounds("settings-accent-select")
            .expect("accent dropdown after custom accent")
            .origin
            .y,
    );

    assert!(
        (select_y_after - select_y_before).abs() < 0.01,
        "selecting an accent color must not shift dropdown vertically: before={select_y_before}, after={select_y_after}"
    );

    assert!(
        !store.read_with(visual_cx, |s, _| {
            s.preferences().monitor_external_session_changes
        }),
        "external session change monitoring must default to off"
    );

    store.update(visual_cx, |store, cx| {
        store.set_auto_pre_trust_workspaces(false, cx);
        store.set_merge_provider_skills_in_slash(true, cx);
        store.set_monitor_external_session_changes(true, cx);
        store.set_notify_on_turn_complete(true, cx);
        store.set_notify_on_approval(false, cx);
        store.set_reduce_motion(true, cx);
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.dismiss_dialogs(cx);
    });

    visual_cx.run_until_parked();

    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_open()));
    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_mounted()));

    view.read_with(visual_cx, |mv, cx| mv.state().read(cx).runtime().clone())
        .flush_db()
        .await;

    let reopened = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("reopen bridge");
    let hydrated = reopened.hydrate_initial_state().expect("rehydrate");
    let prefs = hydrated.persisted_app_state.preferences;

    assert!(!prefs.auto_pre_trust_workspaces);
    assert!(prefs.merge_provider_skills_in_slash);
    assert!(prefs.monitor_external_session_changes);
    assert!(prefs.notify_on_turn_complete);
    assert!(!prefs.notify_on_approval);
    assert!(prefs.reduce_motion);
}

#[gpui::test]
async fn settings_dialog_preserves_zoom_when_leaving_non_appearance_pages(cx: &mut TestAppContext) {
    init_test_app(cx);

    let dir = TempDir::new().expect("temp dir");
    let runtime = AppRuntime::open_in_memory(dir.path()).expect("in-memory runtime");
    let (view, visual_cx) = mount_main_view(runtime, cx);

    let (store, overlays, dialog) = view.read_with(visual_cx, |v, _| {
        (
            v.state().clone(),
            v.overlays().clone(),
            v.settings_dialog().clone(),
        )
    });

    let zoom = store.update(visual_cx, |store, cx| {
        assert!(store.step_font_sizes(1.0, cx));

        (
            store.preferences().font_size,
            store.preferences().transcript_font_size,
        )
    });

    overlays.update(visual_cx, |o, cx| o.open_settings(cx));
    visual_cx.run_until_parked();

    dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Shortcuts, cx)
    });

    overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));
    visual_cx.run_until_parked();

    store.read_with(visual_cx, |store, _| {
        let prefs = store.preferences();

        assert_eq!((prefs.font_size, prefs.transcript_font_size), zoom);
    });
}

#[gpui::test]
async fn settings_dialog_exit_transition_respects_reduce_motion(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays) = view.read_with(visual_cx, |main_view, _| {
        (main_view.state().clone(), main_view.overlays().clone())
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(32));

    let enter_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        enter_frames > 0,
        "opening SettingsDialog should animate entrance frames"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(450));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    overlays.update(visual_cx, |overlays, cx| {
        overlays.dismiss_dialogs(cx);
    });

    visual_cx.run_until_parked();

    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_open()));
    assert!(
        overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_mounted()),
        "SettingsDialog should remain mounted during shrink-fade exit"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(32));

    let exit_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        exit_frames > 0,
        "dismissing SettingsDialog should animate exit frames"
    );

    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(50));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "unmounted SettingsDialog must not leave pending animation frames"
    );

    assert!(
        !overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_mounted()),
        "SettingsDialog must unmount after exit duration"
    );
    assert!(
        visual_cx
            .debug_bounds("modal-card:settings-modal")
            .is_none()
    );

    store.update(visual_cx, |store, cx| {
        store.set_reduce_motion(true, cx);
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "reduce_motion must skip SettingsDialog enter frames"
    );

    overlays.update(visual_cx, |overlays, cx| {
        overlays.dismiss_dialogs(cx);
    });

    visual_cx.run_until_parked();

    assert!(
        !overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_mounted()),
        "reduce_motion must unmount SettingsDialog immediately on dismiss"
    );
}

#[test]
fn shortcut_registry_normalizes_resolves_and_formats_across_platforms() {
    assert_eq!(normalize_shortcut_spec("mod+k"), "secondary-k");
    assert_eq!(normalize_shortcut_spec("mod+shift+o"), "secondary-shift-o");
    assert_eq!(normalize_shortcut_spec("mod+-"), "secondary--");
    assert_eq!(normalize_shortcut_spec("secondary-,"), "secondary-,");

    assert_eq!(
        format_shortcut_for_os("secondary-k", OperatingSystem::Mac).as_deref(),
        Some("⌘K")
    );
    assert_eq!(
        format_shortcut_for_os("secondary-shift-o", OperatingSystem::Mac).as_deref(),
        Some("⇧⌘O")
    );
    assert_eq!(
        format_shortcut_for_os("ctrl-cmd-f", OperatingSystem::Mac).as_deref(),
        Some("⌃⌘F")
    );
    assert_eq!(
        format_shortcut_for_os("secondary-enter", OperatingSystem::Mac).as_deref(),
        Some("⌘↩")
    );
    assert_eq!(
        format_shortcut_for_os("secondary-k", OperatingSystem::Windows).as_deref(),
        Some("Ctrl+K")
    );
    assert_eq!(
        format_shortcut_for_os("secondary-shift-o", OperatingSystem::Windows).as_deref(),
        Some("Ctrl+Shift+O")
    );
    assert_eq!(
        format_shortcut_for_os("alt-left", OperatingSystem::Windows).as_deref(),
        Some("Alt+Left")
    );
    assert_eq!(
        format_shortcut_for_os("f11", OperatingSystem::Windows).as_deref(),
        Some("F11")
    );

    let defaults = BTreeMap::new();

    assert_eq!(
        resolve_shortcut_for_os(ACTION_NAV_BACK, &defaults, OperatingSystem::Mac).as_deref(),
        Some("cmd-[")
    );
    assert_eq!(
        resolve_shortcut_for_os(ACTION_NAV_BACK, &defaults, OperatingSystem::Windows).as_deref(),
        Some("alt-left")
    );
    assert_eq!(
        resolve_shortcut_for_os(ACTION_APP_HIDE, &defaults, OperatingSystem::Mac).as_deref(),
        Some("cmd-h")
    );
    assert_eq!(
        resolve_shortcut_for_os(ACTION_APP_HIDE, &defaults, OperatingSystem::Windows),
        None
    );

    let mut overrides = BTreeMap::new();

    overrides.insert(
        ACTION_NAV_QUICK_SEARCH.to_string(),
        Some("mod+p".to_string()),
    );

    overrides.insert(ACTION_NAV_OPEN_SETTINGS.to_string(), None);

    assert_eq!(
        resolve_shortcut_for_os(
            ACTION_NAV_QUICK_SEARCH,
            &overrides,
            OperatingSystem::Windows
        )
        .as_deref(),
        Some("secondary-p")
    );
    assert_eq!(
        resolve_shortcut_for_os(ACTION_NAV_OPEN_SETTINGS, &overrides, OperatingSystem::Mac),
        None
    );
}

#[gpui::test]
async fn keyboard_shortcuts_and_localized_menus_drive_main_view_actions(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays) = view.read_with(visual_cx, |main_view, _| {
        (main_view.state().clone(), main_view.overlays().clone())
    });

    let en_menu_titles: Vec<String> = visual_cx.update(|_window, cx| {
        build_app_menus(cx)
            .into_iter()
            .map(|menu| menu.name.to_string())
            .collect()
    });

    assert_eq!(
        en_menu_titles,
        vec!["NiuMaDev", "File", "Edit", "View", "Window"]
    );

    let dispatch = |visual_cx: &mut VisualTestContext, spec: &str| {
        let handled = visual_cx.update(|window, cx| {
            let keystroke =
                Keystroke::parse_with_os(spec, cx.platform_info().os).expect("parse keystroke");

            window.dispatch_keystroke(keystroke, cx)
        });

        visual_cx.run_until_parked();

        handled
    };

    assert!(dispatch(visual_cx, "secondary-k"));
    assert!(overlays.read_with(visual_cx, |o, _| o.is_quick_search_open()));

    assert!(dispatch(visual_cx, "secondary-k"));
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_quick_search_open()));

    assert!(dispatch(visual_cx, "secondary-,"));
    assert!(overlays.read_with(visual_cx, |o, _| o.is_settings_open()));

    assert!(dispatch(visual_cx, "secondary-,"));
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_settings_open()));

    assert!(store.read_with(visual_cx, |s, _| s.sidebar_open()));
    assert!(dispatch(visual_cx, "secondary-b"));
    assert!(!store.read_with(visual_cx, |s, _| s.sidebar_open()));
    assert!(dispatch(visual_cx, "secondary-b"));
    assert!(store.read_with(visual_cx, |s, _| s.sidebar_open()));

    // With no workspace added yet, New Chat opens Add Workspace modal.
    assert!(dispatch(visual_cx, "secondary-n"));
    assert!(overlays.read_with(visual_cx, |o, _| o.is_add_workspace_open()));

    overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));

    visual_cx.run_until_parked();

    // Switching locale updates menu titles cleanly.
    store.update(visual_cx, |s, cx| s.toggle_locale(cx));

    visual_cx.run_until_parked();

    let zh_menu_titles: Vec<String> = visual_cx.update(|_window, cx| {
        build_app_menus(cx)
            .into_iter()
            .map(|menu| menu.name.to_string())
            .collect()
    });

    assert_eq!(
        zh_menu_titles,
        vec!["NiuMaDev", "文件", "编辑", "视图", "窗口"]
    );

    // Applying a user override updates both live keymap dispatch and formatted UI labels.
    let mut overrides = BTreeMap::new();

    overrides.insert(
        ACTION_NAV_QUICK_SEARCH.to_string(),
        Some("mod+p".to_string()),
    );

    visual_cx.update(|_window, cx| {
        apply_keybindings(&overrides, cx);
    });

    let label = visual_cx.update(|_window, cx| shortcut_display_label(ACTION_NAV_QUICK_SEARCH, cx));

    assert!(
        matches!(label.as_deref(), Some("⌘P" | "Ctrl+P")),
        "expected formatted shortcut label for override, got {label:?}"
    );

    assert!(dispatch(visual_cx, "secondary-p"));
    assert!(overlays.read_with(visual_cx, |o, _| o.is_quick_search_open()));
}

#[gpui::test]
async fn streaming_append_text_isolates_topbar_sidebar_composer_and_status_bar(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/stream-repo".to_string(),
                Some("Stream".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Live Stream".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat pane exists")
    });

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat.chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("u-1"),
                        turn: 1,
                        text: "Stream tokens".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1000,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("a-1"),
                        turn: 1,
                        text: "Starting".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: true,
                        created_at_ms: 1100,
                    })),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Prompting,
                    title: "Live Stream".to_string(),
                    active_turn_started_at_ms: Some(1000),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let (topbar_before, sidebar_before, composer_before, status_before, chat_before) = view
        .read_with(visual_cx, |v, cx| {
            let ws = v.workspace_view().read(cx);

            (
                v.topbar_render_count(cx),
                v.sidebar_render_count(cx),
                ws.composer_view().read(cx).render_count(),
                ws.status_bar().read(cx).render_count(),
                chat_view.read(cx).render_count(),
            )
        });

    for rev in 2..=6 {
        chat_view.update(visual_cx, |pane, cx| {
            pane.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat.chat_id.clone(),
                    from_revision: rev - 1,
                    to_revision: rev,
                    ops: vec![ViewOp::AppendText {
                        item_id: TranscriptItemId::from("a-1"),
                        delta: format!(" chunk-{rev}"),
                    }],
                }],
                cx,
            );
        });

        visual_cx.run_until_parked();
    }

    let (topbar_after, sidebar_after, composer_after, status_after, chat_after) =
        view.read_with(visual_cx, |v, cx| {
            let ws = v.workspace_view().read(cx);

            (
                v.topbar_render_count(cx),
                v.sidebar_render_count(cx),
                ws.composer_view().read(cx).render_count(),
                ws.status_bar().read(cx).render_count(),
                chat_view.read(cx).render_count(),
            )
        });

    assert_eq!(
        topbar_after, topbar_before,
        "TopbarView must not redraw during append_text"
    );
    assert_eq!(
        sidebar_after, sidebar_before,
        "SidebarView must not redraw during append_text"
    );
    assert_eq!(
        composer_after, composer_before,
        "ComposerView must not redraw during append_text"
    );
    assert_eq!(
        status_after, status_before,
        "StatusBar must not redraw during append_text"
    );
    assert!(
        chat_after > chat_before,
        "ChatView should render streamed chunks"
    );
}

struct MockStreamingClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
}

impl TestAgentClient for MockStreamingClient {
    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        _submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let tx = self.events_tx.clone();

        Box::pin(async move {
            let _ = tx.send(ClientEvent::ThoughtTextDelta {
                delta: "Analyzing repository layout".to_string(),
            });

            let tool_id = ToolCallId::from("tc-edit-1");

            let _ = tx.send(ClientEvent::ToolCallStarted {
                tool_call_id: tool_id.clone(),
                name: "edit_file".to_string(),
                title: "Edit src/lib.rs".to_string(),
                tool_kind: ToolCallType::Edit,
                status: ToolCallStatus::InProgress,
                locations: vec![ToolLocation {
                    path: "src/lib.rs".to_string(),
                    line: Some(1),
                }],
                input_text: None,
            });

            let _ = tx.send(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: tool_id,
                status: Some(ToolCallStatus::Completed),
                diffs: vec![ToolDiff {
                    path: "src/lib.rs".to_string(),
                    old_text: Some("pub fn old() {}\n".to_string()),
                    new_text: "pub fn updated() {}\npub fn added() {}\n".to_string(),
                    change_type: Some(ToolDiffChangeType::Edited),
                    truncated: None,
                    precomputed: None,
                }],
                output_text: Some("Applied edit".to_string()),
                exit_code: Some(0),
                ..ToolCallUpdateData::default()
            }));

            let _ = tx.send(ClientEvent::AssistantTextDelta {
                delta: "Done updating `src/lib.rs`.".to_string(),
            });

            sleep(Duration::from_millis(15)).await;

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }
}

fn mock_streaming_factory() -> Arc<dyn AgentClientFactory> {
    simple_client_factory(|events_tx| MockStreamingClient { events_tx })
}

#[gpui::test]
async fn live_runtime_streaming_turn_and_lru_view_eviction(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");

    let bridge =
        AppRuntime::open_in_memory_with_factory(temp_dir.path(), Some(mock_streaming_factory()))
            .expect("open mock runtime bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view_raw(bridge, cx);

    // Wait for Tokio ChatRuntime boot to settle on real wall time.
    pump_until(visual_cx, |visual_cx| {
        view.read_with(visual_cx, |v, cx| v.state().read(cx).runtime_ready())
    })
    .await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    assert!(store.read_with(visual_cx, |s, _| s.runtime_ready()));

    let ws_id = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace("/tmp/e2e-repo".to_string(), Some("E2E".to_string()), cx)
            .expect("add workspace");

        store
            .create_chat(Some(ws.id.clone()), None, Some("Live Turn".to_string()), cx)
            .expect("create chat");

        ws.id
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    visual_cx.update(|window, cx| {
        composer.update(cx, |composer, cx| {
            composer.set_draft_text("Please update lib.rs", window, cx);
            composer.submit_current(window, cx);
        });
    });

    // Wait for mock turn stream + TurnFooter diff summary to arrive in ChatView.
    for _ in 0..50 {
        visual_cx.run_until_parked();

        let settled = view.read_with(visual_cx, |v, cx| {
            let Some(pane) = v.workspace_view().read(cx).active_chat_view() else {
                return false;
            };

            pane.read(cx)
                .rows()
                .iter()
                .any(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
        });

        if settled {
            break;
        }

        let wait = visual_cx.update(|_window, cx| {
            Tokio::spawn(cx, async {
                sleep(Duration::from_millis(15)).await;
            })
        });

        let _ = wait.await;
    }

    let has_expected_rows = view.read_with(visual_cx, |v, cx| {
        let pane = v
            .workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("chat pane");

        let rows = pane.read(cx).rows();

        let has_user = rows
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::UserMessage(_)));

        let has_work = rows
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::WorkGroup(_)));

        let has_assistant = rows
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::AssistantMarkdown(_)));

        let has_diff_footer = rows.iter().any(|row| {
            matches!(
                row.as_ref(),
                PreparedRow::TurnFooter(footer) if footer.diff_files.len() == 1 && footer.total_added == 2
            )
        });

        has_user && has_work && has_assistant && has_diff_footer
    });

    assert!(
        has_expected_rows,
        "expected UserMessage, WorkGroup, AssistantMarkdown, and TurnFooter with diff counts"
    );

    // Toggle status bar preference item and verify store state updates cleanly.
    store.update(visual_cx, |store, cx| {
        store.toggle_status_bar_item(StatusBarItemId::Ttft, cx);

        let ttft_visible = store
            .preferences()
            .status_bar_items
            .iter()
            .find(|item| item.id == StatusBarItemId::Ttft)
            .is_some_and(|item| item.visible);

        assert!(!ttft_visible);
    });

    // Creating more than MAX_CACHED_BACKGROUND_VIEWS chats evicts oldest cached panes.
    for idx in 0..8 {
        store.update(visual_cx, |store, cx| {
            store
                .create_chat(
                    Some(ws_id.clone()),
                    None,
                    Some(format!("Extra Chat {idx}")),
                    cx,
                )
                .expect("create extra chat");
        });

        visual_cx.run_until_parked();
    }

    let cached_count = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).cached_chat_count()
    });

    assert!(
        cached_count <= MAX_CACHED_BACKGROUND_VIEWS,
        "cached chat panes ({cached_count}) must not exceed MAX_CACHED_BACKGROUND_VIEWS"
    );
}

#[gpui::test]
async fn sidebar_workspace_plus_button_creates_chat_without_collapsing_list(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let dir = TempDir::new().expect("temp dir");
    let bridge = AppRuntime::open_in_memory(dir.path()).expect("open in-memory runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge, cx);

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("Demo".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    visual_cx.run_until_parked();

    let chats_before = store.read_with(visual_cx, |store, _| store.chats().len());

    assert!(
        !store.read_with(visual_cx, |store, _| store.is_workspace_collapsed(&ws.id)),
        "workspace should start expanded"
    );

    let plus_selector: &'static str =
        Box::leak(format!("ws-add-chat:{}", ws.id.as_str()).into_boxed_str());

    click_debug(visual_cx, plus_selector);

    let sidebar = view.read_with(visual_cx, |v, _| v.sidebar().clone());

    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.test_open_new_tab_menu_id()),
        Some(ws.id.clone()),
        "clicking workspace plus button must open NewTabMenu"
    );
    assert!(
        !store.read_with(visual_cx, |store, _| store.is_workspace_collapsed(&ws.id)),
        "clicking workspace plus button must not collapse the workspace list"
    );

    click_debug(visual_cx, "sidebar-new-tab-chat");

    store.read_with(visual_cx, |store, _| {
        assert_eq!(
            store.chats().len(),
            chats_before + 1,
            "selecting New Chat Tab in NewTabMenu must create a new chat"
        );
        assert!(
            !store.is_workspace_collapsed(&ws.id),
            "creating a chat via NewTabMenu must not collapse the workspace list"
        );
    });

    let toggle_selector: &'static str =
        Box::leak(format!("ws-toggle:{}", ws.id.as_str()).into_boxed_str());

    click_debug(visual_cx, toggle_selector);

    assert!(
        store.read_with(visual_cx, |store, _| store.is_workspace_collapsed(&ws.id)),
        "clicking workspace header label should still collapse the workspace list"
    );
}

#[derive(Default)]
struct InteractiveOutcomes {
    permission: Option<PermissionDecision>,
    question: Option<QuestionDecision>,
    url: Option<UrlDecision>,
    prompt_count: usize,
}

struct MockInteractiveClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    outcomes: Arc<Mutex<InteractiveOutcomes>>,
    finish_signal: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
}

impl TestAgentClient for MockInteractiveClient {
    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        _submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let tx = self.events_tx.clone();
        let outcomes = Arc::clone(&self.outcomes);
        let finish_signal = Arc::clone(&self.finish_signal);

        Box::pin(async move {
            outcomes.lock().prompt_count += 1;

            let _ = tx.send(ClientEvent::PlanUpdated(vec![
                PlanStep {
                    content: "Inspect command".to_string(),
                    status: PlanStepStatus::Completed,
                    priority: None,
                },
                PlanStep {
                    content: "Await confirmation".to_string(),
                    status: PlanStepStatus::InProgress,
                    priority: None,
                },
            ]));

            let _ = tx.send(ClientEvent::ToolCallStarted {
                tool_call_id: ToolCallId::from("tc-perm-1"),
                name: "run_command".to_string(),
                title: "ls -la".to_string(),
                tool_kind: ToolCallType::Execute,
                status: ToolCallStatus::InProgress,
                locations: Vec::new(),
                input_text: None,
            });

            // 1. Permission approval roundtrip.
            let (perm_tx, perm_rx) = oneshot::channel();

            let _ = tx.send(ClientEvent::PermissionRequested {
                prompt: PermissionPrompt {
                    permission_request_id: "perm-req-1".to_string(),
                    tool_call_id: ToolCallId::from("tc-perm-1"),
                    title: "Run ls -la".to_string(),
                    tool_type: ToolCallType::Execute,
                    is_question: false,
                    raw_input_preview: Some("ls -la".to_string()),
                    options: vec![
                        PermissionOption {
                            option_id: "allow_once".to_string(),
                            name: "Allow once".to_string(),
                            option_type: PermissionOptionType::AllowOnce,
                            warning: None,
                        },
                        PermissionOption {
                            option_id: "reject_once".to_string(),
                            name: "Deny".to_string(),
                            option_type: PermissionOptionType::RejectOnce,
                            warning: None,
                        },
                    ],
                    subagent_id: None,
                    subagent_label: None,
                    mcp_target: None,
                },
                responder: perm_tx,
            });

            let perm_decision = perm_rx.await.unwrap_or(PermissionDecision::Cancelled);

            outcomes.lock().permission = Some(perm_decision);

            // 2. Question form roundtrip.
            let (q_tx, q_rx) = oneshot::channel();

            let _ = tx.send(ClientEvent::QuestionRequested {
                prompt: QuestionPrompt {
                    question_request_id: "q-req-1".to_string(),
                    source: QuestionPromptSource::ElicitationForm,
                    delivery_mode: Default::default(),
                    source_message_id: None,
                    tool_call_id: None,
                    message: Some("Choose deployment target".to_string()),
                    questions: vec![QuestionField {
                        id: "target".to_string(),
                        header: Some("Target".to_string()),
                        prompt: "Select environment".to_string(),
                        input_type: QuestionFieldType::SingleSelect,
                        options: vec![
                            QuestionOption {
                                id: "staging".to_string(),
                                label: "Staging".to_string(),
                                description: Some("Safe preview".to_string()),
                                recommended: Some(true),
                            },
                            QuestionOption {
                                id: "prod".to_string(),
                                label: "Production".to_string(),
                                description: None,
                                recommended: None,
                            },
                        ],
                        required: true,
                        allow_other: false,
                        other_field_id: None,
                        other_placeholder: None,
                        default_value: None,
                        min_length: None,
                        min_items: None,
                        max_items: None,
                    }],
                    subagent_id: None,
                    subagent_label: None,
                },
                responder: q_tx,
            });

            let q_decision = q_rx.await.unwrap_or(QuestionDecision::Cancelled);

            outcomes.lock().question = Some(q_decision);

            // 3. URL elicitation roundtrip.
            let (url_tx, url_rx) = oneshot::channel();

            let _ = tx.send(ClientEvent::UrlRequested {
                prompt: UrlPrompt {
                    elicitation_request_id: "url-req-1".to_string(),
                    elicitation_id: "elicit-1".to_string(),
                    tool_call_id: None,
                    message: "Authorize OAuth sign-in".to_string(),
                    url: "https://example.com/oauth".to_string(),
                    display_host: "example.com".to_string(),
                    subagent_id: None,
                    subagent_label: None,
                },
                responder: url_tx,
            });

            let url_decision = url_rx.await.unwrap_or(UrlDecision::Cancelled);

            outcomes.lock().url = Some(url_decision);

            let _ = tx.send(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: ToolCallId::from("tc-perm-1"),
                status: Some(ToolCallStatus::Completed),
                output_text: Some("ok".to_string()),
                exit_code: Some(0),
                ..ToolCallUpdateData::default()
            }));

            let long_reply = (0..50)
                .map(|idx| {
                    format!(
                        "All interactive prompts handled: detailed summary paragraph {idx}.\n\n"
                    )
                })
                .collect::<String>();

            let _ = tx.send(ClientEvent::AssistantTextDelta { delta: long_reply });

            let signal_rx = finish_signal.lock().take();

            if let Some(rx) = signal_rx {
                let _ = rx.await;
            }

            let _ = tx.send(ClientEvent::PlanUpdated(vec![
                PlanStep {
                    content: "Inspect command".to_string(),
                    status: PlanStepStatus::Completed,
                    priority: None,
                },
                PlanStep {
                    content: "Await confirmation".to_string(),
                    status: PlanStepStatus::Completed,
                    priority: None,
                },
            ]));

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }
}

#[gpui::test]
async fn interactive_permission_question_url_cards_and_plan_bar_roundtrip(cx: &mut TestAppContext) {
    init_test_app(cx);

    let dir = TempDir::new().expect("temp dir");
    let outcomes = Arc::new(Mutex::new(InteractiveOutcomes::default()));
    let (finish_tx, finish_rx) = oneshot::channel();
    let finish_signal = Arc::new(Mutex::new(Some(finish_rx)));
    let outcomes_for_factory = Arc::clone(&outcomes);

    let bridge = AppRuntime::open_in_memory_with_factory(
        dir.path(),
        Some(simple_client_factory(move |events_tx| {
            MockInteractiveClient {
                events_tx,
                outcomes: Arc::clone(&outcomes_for_factory),
                finish_signal: Arc::clone(&finish_signal),
            }
        })),
    )
    .expect("open interactive runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("Interactive".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, Some("Prompts".to_string()), cx)
            .expect("create chat");
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Run interactive flow", window, cx);
        composer.submit_current(window, cx);
    });

    // Wait for PermissionPrompt card + PlanBar to render.
    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("permission-prompt-card").is_some()
    })
    .await;

    assert!(
        visual_cx.debug_bounds("permission-prompt-card").is_some(),
        "PermissionPromptCard must appear when AwaitingPermission"
    );

    let inline_card_bounds = visual_cx
        .debug_bounds("inline-plan-card")
        .expect("inline PlanCard must appear directly in ChatView once PlanUpdated arrives");

    let inline_step0_bounds = visual_cx
        .debug_bounds("inline-plan-step:0")
        .expect("inline PlanCard step 0 bounds");

    let inline_step1_bounds = visual_cx
        .debug_bounds("inline-plan-step:1")
        .expect("inline PlanCard step 1 bounds");

    assert!(
        visual_cx.debug_bounds("composer-plan-bar").is_none(),
        "sticky PlanBar must stay hidden while inline PlanCard is visible in viewport"
    );

    // Verify WorkGroup reports waiting_approval while permission is pending.
    let waiting_flag = view.read_with(visual_cx, |v, cx| {
        let chat = v
            .workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat");

        chat.read(cx)
            .rows()
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::WorkGroup(wg) if wg.waiting_approval))
    });

    assert!(
        waiting_flag,
        "WorkGroup must show waiting_approval while permission is pending"
    );

    // Approve permission via the Allow once button.
    click_debug_no_park(visual_cx, "permission-opt:allow_once");

    // Wait for QuestionPrompt card to appear.
    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("question-prompt-card").is_some()
    })
    .await;

    assert!(visual_cx.debug_bounds("question-prompt-card").is_some());

    assert_eq!(
        outcomes.lock().permission,
        Some(PermissionDecision::Selected {
            option_id: "allow_once".to_string(),
        })
    );

    // Select Production option and submit.
    click_debug(visual_cx, "question-opt:target:prod");

    click_debug_no_park(visual_cx, "question-submit-btn");

    // Wait for UrlPrompt card to appear.
    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("url-prompt-card").is_some()
    })
    .await;

    assert!(visual_cx.debug_bounds("url-prompt-card").is_some());

    let mut expected_answers = BTreeMap::new();

    expected_answers.insert("target".to_string(), Value::String("prod".to_string()));

    assert_eq!(
        outcomes.lock().question,
        Some(QuestionDecision::Accepted {
            answers: expected_answers,
        })
    );

    // Decline URL prompt; mock streams a long reply while the turn remains active so PlanBar docks.
    click_debug_no_park(visual_cx, "url-decline-btn");

    wait_until(visual_cx, 100, 15, |visual_cx| {
        outcomes.lock().url.is_some() && visual_cx.debug_bounds("composer-plan-bar").is_some()
    })
    .await;

    assert_eq!(outcomes.lock().url, Some(UrlDecision::Declined));

    assert!(
        visual_cx.debug_bounds("composer-plan-bar").is_some(),
        "sticky PlanBar must dock above composer once inline PlanCard scrolls out of view"
    );
    assert!(
        visual_cx.debug_bounds("composer-plan-steps").is_none(),
        "PlanBar step list must be unmounted while collapsed"
    );

    // Toggle docked PlanBar open and closed with spring reveal transition.
    click_debug(visual_cx, "composer-plan-toggle");

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    assert!(visual_cx.debug_bounds("composer-plan-steps").is_some());

    let docked_bar_bounds = visual_cx
        .debug_bounds("composer-plan-bar")
        .expect("docked PlanBar bounds");

    let docked_step0_bounds = visual_cx
        .debug_bounds("composer-plan-step:0")
        .expect("docked PlanBar step 0 bounds");

    let docked_step1_bounds = visual_cx
        .debug_bounds("composer-plan-step:1")
        .expect("docked PlanBar step 1 bounds");

    let inline_step_pitch = f32::from(inline_step1_bounds.origin.y - inline_step0_bounds.origin.y);
    let docked_step_pitch = f32::from(docked_step1_bounds.origin.y - docked_step0_bounds.origin.y);
    let inline_step_inset_x = f32::from(inline_step0_bounds.origin.x - inline_card_bounds.origin.x);
    let docked_step_inset_x = f32::from(docked_step0_bounds.origin.x - docked_bar_bounds.origin.x);

    assert!(
        (f32::from(docked_step0_bounds.size.height) - f32::from(inline_step0_bounds.size.height))
            .abs()
            <= 0.5,
        "docked PlanBar step height ({:?}) should match inline PlanCard step height ({:?})",
        docked_step0_bounds.size.height,
        inline_step0_bounds.size.height,
    );
    assert!(
        (docked_step_pitch - inline_step_pitch).abs() <= 0.5,
        "docked PlanBar step pitch ({docked_step_pitch}) should match inline PlanCard step pitch ({inline_step_pitch})",
    );
    assert!(
        (docked_step_inset_x - inline_step_inset_x).abs() <= 0.5,
        "docked PlanBar horizontal inset ({docked_step_inset_x}) should match inline PlanCard inset ({inline_step_inset_x})",
    );

    click_debug(visual_cx, "composer-plan-toggle");

    assert!(
        visual_cx.debug_bounds("composer-plan-reveal").is_some(),
        "PlanBar step list should remain mounted while its collapse transition plays"
    );

    visual_cx
        .background_executor
        .advance_clock(CollapsibleMotion::EXIT_DURATION + Duration::from_millis(60));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("composer-plan-steps").is_none());

    // Scrolling back to the inline PlanCard must undock PlanBar.
    let active_chat = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat")
    });

    active_chat.update(visual_cx, |chat, cx| {
        chat.scroll_to_top(cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("inline-plan-card").is_some(),
        "inline PlanCard must reappear when scrolled back to top"
    );
    assert!(
        visual_cx.debug_bounds("composer-plan-bar").is_none(),
        "sticky PlanBar must hide again once inline PlanCard is back in view"
    );
    assert!(visual_cx.debug_bounds("url-prompt-card").is_none());

    // Finish the turn: live inline PlanCard collapses into the Worked for inline plan chip.
    let _ = finish_tx.send(());

    wait_until(visual_cx, 100, 15, |visual_cx| {
        view.read_with(visual_cx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .active_chat_view()
                .is_some_and(|chat| chat.read(cx).slots().phase == ChatPhase::Ready)
        })
    })
    .await;

    active_chat.update(visual_cx, |chat, cx| {
        chat.scroll_to_top(cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("inline-plan-card").is_none(),
        "inline PlanCard must collapse once the turn settles"
    );
    assert!(
        visual_cx.debug_bounds("composer-plan-bar").is_none(),
        "sticky PlanBar must stay hidden once the turn settles"
    );

    let work_key = active_chat.read_with(visual_cx, |chat, _| {
        chat.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::WorkGroup(wg) if !wg.plan_steps.is_empty() => Some(wg.key.clone()),
                _ => None,
            })
            .expect("settled WorkGroup must carry turn plan_steps")
    });

    let chip_selector: &'static str = Box::leak(format!("plan-chip:{work_key}").into_boxed_str());

    let work_header_selector: &'static str =
        Box::leak(format!("work-group-header:{work_key}").into_boxed_str());

    let chip_reveal_selector: &'static str =
        Box::leak(format!("plan-chip-reveal:{work_key}").into_boxed_str());

    let chip_bounds = visual_cx
        .debug_bounds(chip_selector)
        .expect("Worked for inline plan chip must render");

    let header_bounds = visual_cx
        .debug_bounds(work_header_selector)
        .expect("Worked for header must render");

    assert!(
        (f32::from(chip_bounds.center().y) - f32::from(header_bounds.center().y)).abs() <= 4.0,
        "plan chip ({chip_bounds:?}) must sit inline on the same row as Worked for ({header_bounds:?})"
    );
    assert!(
        visual_cx.debug_bounds(chip_reveal_selector).is_none(),
        "plan chip checklist must stay collapsed until clicked"
    );

    visual_cx.simulate_click(chip_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds(chip_reveal_selector).is_some(),
        "clicking the Worked for plan chip must reveal the checklist below it"
    );
}

#[gpui::test]
async fn workspace_trust_modal_prompts_for_repo_scripts_and_persists_approval(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");

    fs::write(
        project_dir.path().join(".mcp.json"),
        "{\"mcpServers\":{\"local\":{\"command\":\"node\"}}}\n",
    )
    .expect("write .mcp.json");

    let bridge =
        AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(mock_streaming_factory()))
            .expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("ScriptedRepo".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Trust Check".to_string()),
                cx,
            )
            .expect("create chat");
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Hello scripted repo", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("modal-card:workspace-trust-modal")
                .is_some()
        })
        .await,
        "WorkspaceTrust modal must open when repo contains unapproved .mcp.json"
    );

    click_debug_no_park(visual_cx, "trust-approve-btn");

    // Wait for deferred prompt submission to complete its streamed turn.
    let mut completed = false;

    for _ in 0..120 {
        visual_cx.run_until_parked();

        completed = view.read_with(visual_cx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .active_chat_view()
                .is_some_and(|chat| {
                    chat.read(cx)
                        .rows()
                        .iter()
                        .any(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                })
        });

        if completed {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        completed,
        "approving WorkspaceTrust modal must dispatch the deferred prompt and complete the turn"
    );

    let cached_trust = store.read_with(visual_cx, |store, _| {
        store.repo_script_trust_for(&ws.id).cloned()
    });

    assert!(
        cached_trust.is_some(),
        "approving WorkspaceTrust modal must refresh in-memory repo script trust cache"
    );

    // Provider-level CODEX_HOME override must be honored when writing native Codex trust config.
    let custom_codex_home = data_dir.path().join("custom-codex-home");

    let mut codex_provider = store
        .read_with(visual_cx, |store, _| store.providers().to_vec())
        .into_iter()
        .find(|p| p.ty() == ProviderType::Codex)
        .expect("builtin codex provider");

    if let ProviderOptions::Codex(ref mut opts) = codex_provider.options {
        opts.home_path = custom_codex_home.to_string_lossy().to_string();
    }

    let prepared = bridge
        .prepare_workspace_trust(&ws, &codex_provider, true)
        .await;

    assert!(matches!(
        prepared,
        WorkspaceTrustPrepareResult::Trusted { .. }
    ));

    let written_codex_cfg = custom_codex_home.join("config.toml");

    assert!(
        written_codex_cfg.is_file(),
        "Codex trust config must be written inside custom provider CODEX_HOME"
    );

    let codex_cfg_raw = fs::read_to_string(&written_codex_cfg).expect("read custom codex config");

    assert!(!codex_cfg_raw.contains(r"\\?\"));
    assert!(codex_cfg_raw.contains("trust_level = \"trusted\""));
}

#[test]
fn completion_trigger_detection_and_slash_filtering_handle_boundaries() {
    assert_eq!(
        detect_completion_trigger("/rev", 4),
        Some(CompletionTrigger::Slash {
            range: 0..4,
            query: "rev".to_string(),
        })
    );

    assert_eq!(detect_completion_trigger("/rev arg", 8), None);
    assert_eq!(detect_completion_trigger("hello\n/rev", 10), None);
    assert_eq!(detect_completion_trigger("user@example.com", 16), None);

    assert_eq!(
        detect_completion_trigger("check (@src/ma", 14),
        Some(CompletionTrigger::Mention {
            range: 7..14,
            query: "src/ma".to_string(),
        })
    );

    assert_eq!(
        detect_completion_trigger("first line\n@Cargo", 17),
        Some(CompletionTrigger::Mention {
            range: 11..17,
            query: "Cargo".to_string(),
        })
    );

    let commands = vec![
        MergedSlashCommand {
            command: SlashCommand::command("compact", "Compress conversation history"),
            is_builtin: false,
        },
        MergedSlashCommand {
            command: SlashCommand::command("review", "Review git diff changes"),
            is_builtin: false,
        },
        MergedSlashCommand {
            command: SlashCommand::command("context-review", "Inspect context"),
            is_builtin: false,
        },
    ];

    let filtered = filter_merged_slash_commands(&commands, "rev", 8);

    assert_eq!(filtered.len(), 2);
    assert_eq!(filtered[0].command.name, "review");
    assert_eq!(filtered[1].command.name, "context-review");
}

struct MockCaptureClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    captured: Arc<Mutex<Vec<PromptSubmission>>>,
}

impl TestAgentClient for MockCaptureClient {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
        Box::pin(async {
            Ok(InitializeOutcome {
                agent_name: Some("CaptureMock".to_string()),
                agent_version: Some("1.0".to_string()),
                capabilities: ClientCapabilities {
                    supports_images: true,
                    ..ClientCapabilities::default()
                },
            })
        })
    }

    fn start_chat(
        &self,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async {
            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from("ext-capture-1"),
                config_options: Vec::new(),
                commands: vec![
                    SlashCommand::command("review", "Review current changes"),
                    SlashCommand::command("compact", "Summarize conversation context"),
                ],
            })
        })
    }

    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let tx = self.events_tx.clone();
        let captured = Arc::clone(&self.captured);

        Box::pin(async move {
            let reply = format!("Reply to: {}", submission.text);

            captured.lock().push(submission);

            let _ = tx.send(ClientEvent::AssistantTextDelta { delta: reply });

            sleep(Duration::from_millis(15)).await;

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }
}

fn mock_capture_factory(
    captured: Arc<Mutex<Vec<PromptSubmission>>>,
) -> Arc<dyn AgentClientFactory> {
    simple_client_factory(move |events_tx| MockCaptureClient {
        events_tx,
        captured: Arc::clone(&captured),
    })
}

const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

#[gpui::test]
async fn composer_at_mention_slash_completion_and_image_attachments_roundtrip(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");

    fs::create_dir_all(project_dir.path().join("src")).expect("create src");

    fs::write(
        project_dir.path().join("src/alpha.rs"),
        "pub fn alpha() {}\n",
    )
    .expect("alpha.rs");

    fs::write(project_dir.path().join("src/beta.rs"), "pub fn beta() {}\n").expect("beta.rs");
    fs::write(project_dir.path().join("shot.png"), TINY_PNG).expect("shot.png");

    let captured = Arc::new(Mutex::new(Vec::new()));

    let bridge = AppRuntime::open_in_memory_with_factory(
        data_dir.path(),
        Some(mock_capture_factory(Arc::clone(&captured))),
    )
    .expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("RichComposer".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Composer Test".to_string()),
                cx,
            )
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);

        (
            ws_view.active_chat_view().expect("chat view"),
            ws_view.composer_view().clone(),
        )
    });

    // Inject slash commands into ChatView slots to exercise `/` completion immediately.
    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 0,
                to_revision: 1,
                ops: vec![ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::Commands(vec![
                        SlashCommand::command("review", "Review current changes"),
                        SlashCommand::command("compact", "Summarize conversation context"),
                    ]),
                }],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    // 1. Slash command completion (`/` merges built-in + agent commands; `/comp` -> `/compact `).
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/", window, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_some()
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.completion_item_count()),
        9
    );
    assert!(
        visual_cx
            .debug_bounds("completion-builtin-badge:new")
            .is_some()
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/com", window, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.completion_item_count()),
        1
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.confirm_completion_for_test(window, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/compact "
    );
    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_none()
    );

    // 2. `@` file fuzzy search & chip insertion.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("inspect @alp", window, cx);
    });

    wait_until(visual_cx, 80, 15, |visual_cx| {
        composer.read_with(visual_cx, |c, _| c.completion_item_count()) > 0
    })
    .await;

    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_some()
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.confirm_completion_for_test(window, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "inspect @src/alpha.rs "
    );
    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_none(),
        "confirming @mention must keep inline path without reopening completion popup"
    );
    assert!(visual_cx.debug_bounds("composer-ref-chip:0").is_some());

    let refs = composer.read_with(visual_cx, |c, _| c.references().to_vec());

    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].relative_path, "src/alpha.rs");

    // 3. Image attachment via file drop/picker + thumbnail removal + direct BlobStore attachment.
    composer.update(visual_cx, |composer, cx| {
        composer.attach_paths_for_test(vec![project_dir.path().join("shot.png")], cx);
    });

    wait_until(visual_cx, 80, 15, |visual_cx| {
        composer.read_with(visual_cx, |c, _| c.attachments_len()) == 1
    })
    .await;

    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 1);

    let thumb_bounds = visual_cx
        .debug_bounds("composer-att-thumb:0")
        .expect("composer attachment thumbnail");

    // Clicking the draft thumbnail must open the image lightbox preview.
    visual_cx.simulate_click(thumb_bounds.center(), Modifiers::none());

    let lightbox = view.read_with(visual_cx, |v, _| v.image_lightbox().clone());

    wait_until(visual_cx, 60, 10, |visual_cx| {
        lightbox.read_with(visual_cx, |lb, _| lb.is_ready())
    })
    .await;

    assert!(
        visual_cx.debug_bounds("image-lightbox-dialog").is_some(),
        "clicking composer attachment thumbnail must open lightbox"
    );
    assert_eq!(lightbox.read_with(visual_cx, |lb, _| lb.image_count()), 1);

    visual_cx.simulate_keystrokes("escape");

    for _ in 0..30 {
        visual_cx.run_until_parked();

        let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());

        if !overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_mounted()) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(20))
            .await;
    }

    click_debug(visual_cx, "composer-remove-att:0");

    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 0);
    assert!(
        !view
            .read_with(visual_cx, |v, _| v.overlays().clone())
            .read_with(visual_cx, |o, _| o.is_image_lightbox_open()),
        "clicking remove button must not reopen lightbox"
    );

    // Re-attach PNG bytes directly and submit the prompt.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.attach_image_for_test(TINY_PNG.to_vec(), "image/png", cx);
        composer.submit_current(window, cx);
    });

    wait_until(visual_cx, 120, 15, |_visual_cx| !captured.lock().is_empty()).await;

    let submissions = captured.lock().clone();

    assert_eq!(submissions.len(), 1);
    assert_eq!(submissions[0].text, "inspect @src/alpha.rs");
    assert_eq!(submissions[0].images.len(), 1);
    assert_eq!(submissions[0].images[0].media_type, "image/png");
    assert!(!submissions[0].images[0].base64_data.is_empty());
    assert_eq!(submissions[0].references.len(), 1);
    assert_eq!(submissions[0].references[0].relative_path, "src/alpha.rs");

    // Draft and attachment strip must be cleared after submit.
    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 0);
    assert!(composer.read_with(visual_cx, |c, _| c.references().is_empty()));
}

#[gpui::test]
async fn composer_toolbar_positions_mode_left_and_model_with_effort_radio_group_right(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let dir = TempDir::new().expect("temp dir");
    let bridge = AppRuntime::open_in_memory(dir.path()).expect("open bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("ToolbarTest".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, Some("Selectors".to_string()), cx)
            .expect("create chat");
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let config_events = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let events_sink = Arc::clone(&config_events);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&composer, move |_composer, event: &ComposerEvent, _cx| {
            if let ComposerEvent::SetConfigOption { config_id, value } = event {
                events_sink.lock().push((config_id.clone(), value.clone()));
            }
        })
        .detach();
    });

    let mode_option = ChatConfigOption::select(
        "mode",
        "Mode",
        "default",
        vec![
            ConfigSelectOption::new("default", "Default"),
            ConfigSelectOption::new("auto", "Auto"),
        ],
    );

    let model_option = ChatConfigOption::select(
        "model",
        "Model",
        "gemini-4",
        vec![
            ConfigSelectOption::new("gemini-4", "Gemini 4 Neon")
                .with_description("Flagship reasoning model"),
            ConfigSelectOption::new("gemini-4-flash", "Gemini 4 Flash")
                .with_description("Fast iteration model"),
        ],
    );

    let effort_option = ChatConfigOption::select(
        "thought_level",
        "Reasoning",
        "medium",
        vec![
            ConfigSelectOption::new("low", "Low"),
            ConfigSelectOption::new("medium", "Medium"),
            ConfigSelectOption::new("high", "High"),
        ],
    );

    let base_slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![mode_option.clone(), model_option.clone(), effort_option],
        usage: Some(ContextUsage::new(24_000, 1_000_000)),
        ..ViewSlots::default()
    };

    let provider_id = ProviderId::from("antigravity");

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Antigravity,
                true,
                &base_slots,
                false,
            ),
            cx,
        );
    });

    visual_cx.run_until_parked();

    // Verify toolbar order: mode on left, model on right immediately left of context usage ring,
    // and no standalone effort dropdown in the toolbar.
    let mode_bounds = visual_cx
        .debug_bounds("composer-cfg-mode")
        .expect("mode selector bounds");

    let model_bounds = visual_cx
        .debug_bounds("composer-model-select")
        .expect("model selector bounds");

    let usage_bounds = visual_cx
        .debug_bounds("composer-context-usage")
        .expect("context usage bounds");

    assert!(
        mode_bounds.origin.x < model_bounds.origin.x,
        "permission mode selector must sit left of model selector: mode={:?}, model={:?}",
        mode_bounds.origin.x,
        model_bounds.origin.x
    );
    assert!(
        model_bounds.right() <= usage_bounds.left() + px(2.0),
        "model selector must sit left of context usage indicator: model_right={:?}, usage_left={:?}",
        model_bounds.right(),
        usage_bounds.left()
    );
    assert!(
        visual_cx
            .debug_bounds("composer-cfg-thought_level")
            .is_none(),
        "standalone effort selector must be removed from the toolbar"
    );

    // Open model popover and verify model list + horizontal reasoning radio group in footer.
    visual_cx.simulate_click(model_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("composer-model-popover").is_some());
    assert!(
        visual_cx
            .debug_bounds("composer-model-options-footer")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("segmented-pill:composer-extra-thought_level")
            .is_some(),
        "reasoning effort footer must render nmd_ui SegmentedControl with animated pill"
    );

    let low_bounds = visual_cx
        .debug_bounds("segmented-item:composer-extra-thought_level:0")
        .expect("low effort segment bounds");

    let med_bounds = visual_cx
        .debug_bounds("segmented-item:composer-extra-thought_level:1")
        .expect("medium effort segment bounds");

    let high_bounds = visual_cx
        .debug_bounds("segmented-item:composer-extra-thought_level:2")
        .expect("high effort segment bounds");

    assert!(
        low_bounds.origin.x < med_bounds.origin.x && med_bounds.origin.x < high_bounds.origin.x,
        "reasoning effort radio group must be laid out horizontally"
    );
    assert!(
        (f32::from(low_bounds.origin.y) - f32::from(high_bounds.origin.y)).abs() < 2.0,
        "reasoning effort radio options must align on a single horizontal row"
    );

    // Clicking an effort radio emits SetConfigOption and keeps the popover open.
    visual_cx.simulate_click(high_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        config_events.lock().as_slice(),
        &[("thought_level".to_string(), "high".to_string())]
    );
    assert!(
        visual_cx.debug_bounds("composer-model-popover").is_some(),
        "selecting a reasoning effort option must keep the model popover open"
    );

    // Clicking a model option while extra options exist also keeps the popover open.
    click_debug(visual_cx, "composer-model-opt:gemini-4-flash");

    assert_eq!(
        config_events.lock().as_slice(),
        &[
            ("thought_level".to_string(), "high".to_string()),
            ("model".to_string(), "gemini-4-flash".to_string()),
        ]
    );
    assert!(
        visual_cx.debug_bounds("composer-model-popover").is_some(),
        "selecting a model with footer options present keeps popover open"
    );

    // Without extra options, the footer disappears and clicking a model closes the popover.
    let no_effort_slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![mode_option, model_option],
        usage: base_slots.usage,
        ..ViewSlots::default()
    };

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws),
                provider_id,
                ProviderType::Antigravity,
                true,
                &no_effort_slots,
                false,
            ),
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("composer-model-options-footer")
            .is_none(),
        "footer must hide when no extra options are present"
    );
}

fn build_multi_turn_snapshot(chat_id: &ChatId, turn_count: usize) -> ChatSnapshot {
    let mut items = Vec::with_capacity(turn_count * 2);

    for turn_idx in 0..turn_count {
        let turn_num = (turn_idx + 1) as u32;
        let base_ts = 1_700_000_000_000 + (turn_idx as u64) * 5_000;

        items.push(TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from(format!("u-{turn_num}")),
            turn: turn_num,
            text: format!(
                "Question for turn {turn_num}: explain layout bounds and scroll behavior"
            ),
            attachments: Vec::new(),
            references: None,
            created_at_ms: base_ts,
        })));

        items.push(TranscriptItem::AssistantMessage(Box::new(
            AssistantMessageItem {
                id: TranscriptItemId::from(format!("a-{turn_num}")),
                turn: turn_num,
                text: format!(
                    "Answer for turn {turn_num}.\n\n\
                     Paragraph one detailing virtual list behavior, item bounds, and frame probes.\n\n\
                     Paragraph two verifying vertical spacing so multiple turns span several screens.\n\n\
                     Paragraph three rounding out turn {turn_num} height cleanly."
                ),
                streaming: false,
                images: None,
                async_questions: None,
                created_at_ms: base_ts + 500,
            },
        )));
    }

    let total_items = items.len();

    ChatSnapshot {
        chat_id: chat_id.clone(),
        cursor: ViewCursor {
            revision: 1,
            start_index: 0,
            end_index: total_items,
            total_items,
        },
        items,
        slots: ViewSlots {
            phase: ChatPhase::Ready,
            title: "Minimap Test".to_string(),
            ..ViewSlots::default()
        },
    }
}

#[gpui::test]
async fn minimap_caps_resting_bars_expands_on_hover_and_stretches_fisheye(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/minimap-repo".to_string(),
                Some("Minimap".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Minimap Chat".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, minimap_view) = view.read_with(visual_cx, |v, cx| {
        let ws = v.workspace_view().read(cx);

        (
            ws.active_chat_view().expect("active chat view"),
            ws.minimap_view().clone(),
        )
    });

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(build_multi_turn_snapshot(&chat.chat_id, 24), cx);
    });

    visual_cx.run_until_parked();

    let minimap_bounds = visual_cx
        .debug_bounds("transcript-minimap")
        .expect("minimap rail bounds must render for >= 2 turns");

    let resting = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    assert_eq!(resting.turn_count, 24);
    assert_eq!(
        resting.visible_bar_count, MINIMAP_RESTING_MAX_BARS,
        "at rest minimap must display at most 15 horizontal bars"
    );
    assert_eq!(
        resting.active_bar_count, 1,
        "strictly one horizontal bar must be highlighted at rest"
    );
    assert_eq!(resting.active_turn_index, Some(23));
    assert!(
        visual_cx
            .debug_bounds("transcript-minimap-preview")
            .is_none(),
        "preview card must stay hidden when not hovered"
    );

    // Reset ChatView render count to prove hovering & animating MinimapView causes 0 ChatView re-renders.
    chat_view.read_with(visual_cx, |pane, _| pane.reset_render_count());

    // Hover over the center of the minimap rail to trigger spring expansion + fisheye stretch.
    visual_cx.simulate_mouse_move(minimap_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    // Advance one frame and verify smooth fade-in expansion is in motion.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(24));

    let scheduled = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert!(scheduled > 0, "hover expansion must schedule spring frames");

    visual_cx.run_until_parked();

    let mid = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    assert!(
        mid.expand_progress > 0.0 && mid.expand_progress < 1.0,
        "intermediate frame must smoothly animate fade-in: expand={}",
        mid.expand_progress
    );
    assert_eq!(
        mid.active_bar_count, 1,
        "strictly one bar must remain highlighted mid-animation"
    );

    // Pump frames until spring settles.
    for _ in 0..40 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(16));

        let ran = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();

        if ran == 0 {
            break;
        }
    }

    let expanded = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    assert_eq!(
        expanded.visible_bar_count, 24,
        "hovering must fade in additional bars beyond 15"
    );
    assert_eq!(
        expanded.active_bar_count, 1,
        "strictly one bar must be highlighted when expanded"
    );
    assert!(
        visual_cx
            .debug_bounds("transcript-minimap-preview")
            .is_some(),
        "hovering a bar must display the turn preview card"
    );

    // Verify dynamic fisheye stretch: hovered bar must be wider than distant resting bars.
    let hovered_bar = expanded
        .bars
        .iter()
        .find(|bar| bar.is_hovered)
        .expect("one bar must be hovered");

    let distant_bar = expanded.bars.first().expect("first bar exists");

    assert!(
        hovered_bar.width > distant_bar.width + 6.0,
        "pointed bar must stretch noticeably wider than distant bars: hovered={}, distant={}",
        hovered_bar.width,
        distant_bar.width
    );

    // Hovering and animating MinimapView must cause 0 re-renders of ChatView.
    let chat_renders_during_hover = chat_view.read_with(visual_cx, |pane, _| pane.render_count());

    assert_eq!(
        chat_renders_during_hover, 0,
        "MinimapView hover/spring frames must not re-render ChatView"
    );

    // Move cursor away and verify smooth fade-out collapse back to 15 bars.
    visual_cx.simulate_mouse_move(point(px(640.0), px(280.0)), None, Modifiers::none());
    visual_cx.run_until_parked();

    for _ in 0..40 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(16));

        let ran = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();

        if ran == 0 {
            break;
        }
    }

    let collapsed = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    assert_eq!(collapsed.visible_bar_count, MINIMAP_RESTING_MAX_BARS);
    assert_eq!(collapsed.active_bar_count, 1);
    assert!(
        visual_cx
            .debug_bounds("transcript-minimap-preview")
            .is_none()
    );

    // Under reduce_motion, hovering snaps immediately to expanded bars with 0 scheduled frames.
    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));

    let minimap_bounds = visual_cx
        .debug_bounds("transcript-minimap")
        .expect("minimap bounds");

    visual_cx.simulate_mouse_move(minimap_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    let snapped = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    assert_eq!(snapped.visible_bar_count, 24);
    assert!((snapped.expand_progress - 1.0).abs() < 0.001);

    let frames_under_reduce_motion = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(frames_under_reduce_motion, 0);
}

#[gpui::test]
async fn minimap_tracks_exact_scroll_position_jumps_and_isolates_streaming(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/minimap-scroll-repo".to_string(),
                Some("Scroll".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Scroll Chat".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, minimap_view) = view.read_with(visual_cx, |v, cx| {
        let ws = v.workspace_view().read(cx);

        (
            ws.active_chat_view().expect("active chat view"),
            ws.minimap_view().clone(),
        )
    });

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(build_multi_turn_snapshot(&chat.chat_id, 16), cx);
    });

    visual_cx.run_until_parked();

    // Initially at bottom: turn 15 active, strictly 1 bar highlighted.
    let at_bottom = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    assert_eq!(at_bottom.active_turn_index, Some(15));
    assert_eq!(at_bottom.active_bar_count, 1);

    // Scroll to top: turn 0 active, strictly 1 bar highlighted.
    chat_view.update(visual_cx, |pane, cx| {
        pane.scroll_to_top(cx);
    });

    visual_cx.run_until_parked();

    let at_top = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    assert_eq!(at_top.active_turn_index, Some(0));
    assert_eq!(at_top.active_bar_count, 1);

    // Click the center of the minimap rail -> jumps cleanly to a middle turn and stays accurate.
    click_debug(visual_cx, "transcript-minimap");

    for _ in 0..20 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(16));

        let ran = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();

        if ran == 0 {
            break;
        }
    }

    let at_mid = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    let mid_active = at_mid
        .active_turn_index
        .expect("middle jump must highlight an active turn");

    assert!(
        (6..=9).contains(&mid_active),
        "clicking center of 16-turn minimap must jump to middle turn, got {mid_active}"
    );
    assert_eq!(at_mid.active_bar_count, 1);

    // Move cursor off minimap, scroll back to bottom, and verify streaming append_text causes
    // 0 MinimapView re-renders.
    visual_cx.simulate_mouse_move(point(px(640.0), px(280.0)), None, Modifiers::none());

    chat_view.update(visual_cx, |pane, cx| {
        pane.scroll_to_bottom(cx);
    });

    visual_cx.run_until_parked();

    for _ in 0..40 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(16));

        let ran = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();

        if ran == 0 {
            break;
        }
    }

    minimap_view.read_with(visual_cx, |minimap, _| minimap.reset_render_count());

    for (offset, chunk) in [" alpha", " beta", " gamma", " delta", " epsilon"]
        .into_iter()
        .enumerate()
    {
        let from_revision = 1 + offset as u64;
        let to_revision = from_revision + 1;

        chat_view.update(visual_cx, |pane, cx| {
            pane.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat.chat_id.clone(),
                    from_revision,
                    to_revision,
                    ops: vec![ViewOp::AppendText {
                        item_id: TranscriptItemId::from("a-16"),
                        delta: chunk.to_string(),
                    }],
                }],
                cx,
            );
        });

        visual_cx.run_until_parked();
    }

    let minimap_renders = minimap_view.read_with(visual_cx, |minimap, _| minimap.render_count());

    assert_eq!(
        minimap_renders, 0,
        "streaming append_text frames must not re-render MinimapView"
    );
}

#[gpui::test]
async fn transcript_cross_block_selection_menus_quote_copy_and_links_roundtrip(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("sel-repo");

    fs::create_dir_all(workspace_dir.join("src")).expect("create workspace src dir");
    fs::write(workspace_dir.join("src/main.rs"), "fn main() {}\n").expect("write main.rs");

    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                workspace_dir.to_string_lossy().to_string(),
                Some("SelRepo".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Selection Chat".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer_view) = view.read_with(visual_cx, |v, cx| {
        let ws = v.workspace_view().read(cx);

        (
            ws.active_chat_view().expect("active chat view"),
            ws.composer_view().clone(),
        )
    });

    let md = concat!(
        "Intro paragraph with [src/main.rs](src/main.rs) and [Zed](https://zed.dev).\n\n",
        "```rust\nfn main() {\n    println!(\"hello\");\n}\n```\n\n",
        "Closing paragraph text.\n\n",
        "src/main.rs\n\n",
        "https://zed.dev/docs"
    );

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat.chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("u-sel-1"),
                        turn: 1,
                        text: "Review the code".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1000,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("a-sel-1"),
                        turn: 1,
                        text: md.to_string(),
                        streaming: false,
                        images: None,
                        async_questions: None,
                        created_at_ms: 1500,
                    })),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Selection Chat".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    // 1. Drag across paragraph 0 -> code block 1 -> paragraph 2 inside row 1.
    let p0_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 0))
        .expect("paragraph 0 bounds");

    let p2_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 2))
        .expect("paragraph 2 bounds");

    let drag_start = point(p0_bounds.left() + px(4.0), p0_bounds.center().y);
    let drag_end = point(p2_bounds.right() - px(4.0), p2_bounds.center().y);

    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let cross_text = chat_view.read_with(visual_cx, |pane, _| pane.selected_text());

    assert!(
        cross_text.contains("Intro paragraph")
            && cross_text.contains("fn main()")
            && cross_text.contains("Closing"),
        "cross-block selection must span paragraph, code block, and closing paragraph: got {cross_text:?}"
    );
    assert!(
        visual_cx
            .debug_bounds("transcript-selection-menu")
            .is_some(),
        "SelectionMenu must open on mouse up"
    );
    assert!(visual_cx.debug_bounds("selection-menu-copy").is_some());
    assert!(visual_cx.debug_bounds("selection-menu-quote").is_some());
    assert!(visual_cx.debug_bounds("selection-menu-open-file").is_none());

    // Keyboard Cmd+C / Ctrl+C copies selection directly to clipboard.
    let copy_stroke = if cfg!(target_os = "macos") {
        "cmd-c"
    } else {
        "ctrl-c"
    };

    visual_cx.simulate_keystrokes(copy_stroke);
    visual_cx.run_until_parked();

    let clip_text = visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("clipboard must contain copied selection");

    assert_eq!(clip_text, cross_text);

    // Drag again and click Quote -> inserts formatted blockquote into Composer.
    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    click_debug(visual_cx, "selection-menu-quote");

    let draft_after_quote = composer_view.read_with(visual_cx, |c, cx| c.draft_text_for_test(cx));

    assert!(
        draft_after_quote.starts_with("> ") && draft_after_quote.contains("fn main()"),
        "Quote must insert Markdown blockquote into Composer: got {draft_after_quote:?}"
    );
    assert!(
        visual_cx
            .debug_bounds("transcript-selection-menu")
            .is_none(),
        "Quote must dismiss SelectionMenu"
    );

    // 2. Selecting a local file path shows Open File + Add @Ref and adds a workspace reference.
    let path_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 3))
        .expect("local path paragraph bounds");

    let path_start = point(path_bounds.left() + px(1.0), path_bounds.center().y);
    let path_end = point(path_bounds.right() - px(1.0), path_bounds.center().y);

    visual_cx.simulate_mouse_down(path_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(path_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(path_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("selection-menu-open-file").is_some(),
        "local file selection must expose Open File"
    );

    click_debug(visual_cx, "selection-menu-add-ref");

    // Poll briefly for background Tokio file resolution to deliver the @Ref chip.
    let _ = pump_until(visual_cx, |vcx| {
        composer_view.read_with(vcx, |c, _| !c.references_for_test().is_empty())
    })
    .await;

    let refs = composer_view.read_with(visual_cx, |c, _| c.references_for_test().to_vec());

    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].relative_path, "src/main.rs");

    // 3. Selecting an external URL shows Open Link.
    let url_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 4))
        .expect("url paragraph bounds");

    let url_start = point(url_bounds.left() + px(1.0), url_bounds.center().y);
    let url_end = point(url_bounds.right() - px(1.0), url_bounds.center().y);

    visual_cx.simulate_mouse_down(url_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(url_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(url_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("selection-menu-open-link").is_some(),
        "URL selection must expose Open Link"
    );

    // 4. Left-clicking an inline local Markdown link opens LinkMenu with local file actions.
    let local_link_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.link_bounds("src/main.rs"))
        .expect("local link bounds");

    visual_cx.simulate_click(local_link_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("transcript-link-menu").is_some());
    assert!(visual_cx.debug_bounds("link-menu-open-file").is_some());
    assert!(visual_cx.debug_bounds("link-menu-reveal").is_some());
    assert!(visual_cx.debug_bounds("link-menu-add-ref").is_some());
    assert!(visual_cx.debug_bounds("link-menu-copy-path").is_some());

    click_debug(visual_cx, "link-menu-copy-relative");

    assert!(visual_cx.debug_bounds("transcript-link-menu").is_none());

    let copied_rel = visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("clipboard must contain relative path");

    assert_eq!(copied_rel, "src/main.rs");

    // 5. Left-clicking an inline external Markdown link opens external LinkMenu; Escape dismisses.
    let ext_link_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.link_bounds("https://zed.dev"))
        .expect("external link bounds");

    visual_cx.simulate_click(ext_link_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("transcript-link-menu").is_some());
    assert!(visual_cx.debug_bounds("link-menu-open-external").is_some());
    assert!(visual_cx.debug_bounds("link-menu-copy-url").is_some());

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("transcript-link-menu").is_none(),
        "Escape must dismiss LinkMenu"
    );
}

#[gpui::test]
async fn settings_agent_providers_navigation_and_master_detail_render(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (overlays, settings_dialog) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.overlays().clone(),
            main_view.settings_dialog().clone(),
        )
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("settings-nav-group:Agent").is_some(),
        "Settings sidebar must render the Agent group header"
    );
    assert!(
        visual_cx
            .debug_bounds("settings-nav-item:Providers")
            .is_some(),
        "Settings sidebar must render the Providers sub-item under Agent"
    );

    settings_dialog.update(visual_cx, |dialog, cx| {
        dialog.set_section_for_test(SettingsSection::Providers, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("settings-providers-panel").is_some(),
        "Providers section must render full-bleed master-detail panel"
    );
    assert!(
        visual_cx
            .debug_bounds("provider-rail-row:antigravity")
            .is_some()
    );
    assert!(visual_cx.debug_bounds("provider-rail-row:claude").is_some());
    assert!(visual_cx.debug_bounds("provider-rail-row:codex").is_some());
    assert!(visual_cx.debug_bounds("provider-rail-row:dsh").is_some());
    assert!(visual_cx.debug_bounds("provider-rail-global-env").is_some());

    // Select Claude Code (two-word name) and verify the detail title stays strictly single-line.
    let panel =
        settings_dialog.read_with(visual_cx, |dlg, _| dlg.providers_panel_for_test().clone());

    panel.update(visual_cx, |panel, cx| {
        panel.select_provider_for_test(ProviderId::from("claude"), cx);
    });

    visual_cx.run_until_parked();

    let title_bounds = visual_cx
        .debug_bounds("provider-detail-title")
        .expect("provider detail title must render");

    assert!(
        title_bounds.size.height <= px(28.0),
        "provider detail title must stay on a single line, got {:?}",
        title_bounds.size.height
    );

    // Seed discovered models and verify merged single-row default selectors, compact row height,
    // and editing a model's display name and ID via the edit modal.
    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    store.update(visual_cx, |s, cx| {
        s.set_provider_discovered_models(
            ProviderId::from("claude"),
            vec![
                DiscoveredProviderModel {
                    slug: "claude-sonnet-4".to_string(),
                    name: "Claude Sonnet 4".to_string(),
                    description: Some("Balanced model".to_string()),
                    is_default: Some(true),
                    options: None,
                },
                DiscoveredProviderModel {
                    slug: "claude-opus-4".to_string(),
                    name: "Claude Opus 4".to_string(),
                    description: Some("Deep reasoning".to_string()),
                    is_default: None,
                    options: None,
                },
            ],
            cx,
        );
    });

    visual_cx.run_until_parked();

    let model_sel_bounds = visual_cx
        .debug_bounds("provider-default-model")
        .expect("default model select");

    let effort_sel_bounds = visual_cx
        .debug_bounds("provider-default-effort")
        .expect("default effort select");

    assert!(
        (model_sel_bounds.center().y - effort_sel_bounds.center().y).abs() <= px(4.0),
        "default model and default effort selectors must be on the same horizontal row"
    );

    let sonnet_initial = visual_cx
        .debug_bounds("provider-model-row:claude-sonnet-4")
        .expect("sonnet model row");

    let opus_initial = visual_cx
        .debug_bounds("provider-model-row:claude-opus-4")
        .expect("opus model row");

    assert!(
        sonnet_initial.size.height <= px(30.0),
        "compact model row must be <= 30px tall, got {:?}",
        sonnet_initial.size.height
    );
    assert!(sonnet_initial.center().y < opus_initial.center().y);

    // Scroll the detail pane so the model list rows sit inside the visible scroll viewport
    // before simulating drag-and-drop and click interactions.
    let scroll_shift = (sonnet_initial.origin.y - px(260.0)).max(px(0.0));

    panel.update(visual_cx, |panel, cx| {
        panel.scroll_detail_to_offset_for_test(-scroll_shift, cx);
    });

    visual_cx.run_until_parked();

    let sonnet_row = visual_cx
        .debug_bounds("provider-model-row:claude-sonnet-4")
        .expect("visible sonnet model row");

    let opus_row = visual_cx
        .debug_bounds("provider-model-row:claude-opus-4")
        .expect("visible opus model row");

    // Verify the Hide button sits to the right of the Edit button (last button on the row).
    let sonnet_edit_btn = visual_cx
        .debug_bounds("model-edit-claude-sonnet-4")
        .expect("sonnet edit button");

    let sonnet_hide_btn = visual_cx
        .debug_bounds("model-hide-claude-sonnet-4")
        .expect("sonnet hide button");

    assert!(
        sonnet_hide_btn.origin.x > sonnet_edit_btn.origin.x,
        "hide button must be placed after the edit button"
    );

    // Drag claude-sonnet-4 down onto claude-opus-4 to reorder.
    visual_cx.simulate_mouse_down(sonnet_row.center(), MouseButton::Left, Modifiers::none());

    visual_cx.simulate_mouse_move(
        point(sonnet_row.center().x, sonnet_row.center().y + px(12.0)),
        Some(MouseButton::Left),
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_move(
        opus_row.center(),
        Some(MouseButton::Left),
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(opus_row.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let sonnet_after = visual_cx
        .debug_bounds("provider-model-row:claude-sonnet-4")
        .expect("sonnet row after drag");

    let opus_after = visual_cx
        .debug_bounds("provider-model-row:claude-opus-4")
        .expect("opus row after drag");

    assert!(
        opus_after.center().y < sonnet_after.center().y,
        "dragging claude-sonnet-4 onto claude-opus-4 must move claude-opus-4 above"
    );

    // Click Hide on claude-opus-4 and confirm it stays in-place (above claude-sonnet-4)
    // instead of jumping into a separate Hidden section below.
    click_debug(visual_cx, "model-hide-claude-opus-4");

    let opus_hidden_bounds = visual_cx
        .debug_bounds("provider-model-row:claude-opus-4")
        .expect("hidden opus row stays rendered");

    let sonnet_after_hide = visual_cx
        .debug_bounds("provider-model-row:claude-sonnet-4")
        .expect("sonnet row after hiding opus");

    assert!(
        opus_hidden_bounds.center().y < sonnet_after_hide.center().y,
        "hiding claude-opus-4 must keep it in-place instead of moving it to a separate Hidden section"
    );

    // Verify Save, Revert, and Allow-bypass controls have been removed.
    assert!(
        visual_cx.debug_bounds("provider-save-btn").is_none(),
        "Save button must be removed"
    );
    assert!(
        visual_cx.debug_bounds("provider-revert-btn").is_none(),
        "Revert button must be removed"
    );
    assert!(
        visual_cx.debug_bounds("provider-allow-bypass").is_none(),
        "Allow bypass toggle must be removed"
    );
    assert!(
        visual_cx
            .debug_bounds("provider-default-permission")
            .is_some(),
        "Default permission selector must render in Providers settings"
    );

    panel.update(visual_cx, |panel, cx| {
        panel.edit_model_via_modal_for_test(
            "claude-sonnet-4",
            "Sonnet Custom",
            "claude-sonnet-custom",
            cx,
        );
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.provider_by_id(&ProviderId::from("claude"))
                    .and_then(|p| p.models.as_ref())
                    .is_some_and(|m| {
                        m.custom_models
                            .iter()
                            .any(|entry| entry.slug == "claude-sonnet-custom")
                    })
            })
        })
        .await,
        "custom model edit should persist to store"
    );

    let claude_models = store.read_with(visual_cx, |s, _| {
        s.provider_by_id(&ProviderId::from("claude"))
            .and_then(|p| p.models.clone())
            .expect("claude model settings persisted immediately")
    });

    assert!(claude_models.custom_models.iter().any(|entry| {
        entry.slug == "claude-sonnet-custom" && entry.name.as_deref() == Some("Sonnet Custom")
    }));
    assert!(
        claude_models
            .hidden_models
            .iter()
            .any(|slug| slug == "claude-opus-4"),
        "clicking the Hide button must persist claude-opus-4 in hidden_models"
    );
    assert!(
        claude_models
            .hidden_models
            .iter()
            .any(|slug| slug == "claude-sonnet-4")
    );
    assert_eq!(
        claude_models
            .model_order
            .iter()
            .position(|slug| slug == "claude-opus-4"),
        Some(0),
        "drag-and-drop reorder must persist claude-opus-4 at index 0"
    );
}

#[gpui::test]
async fn settings_providers_wizard_secrets_global_env_and_restart_persistence(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (overlays, settings_dialog) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.overlays().clone(),
            main_view.settings_dialog().clone(),
        )
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });

    let panel = settings_dialog.update(visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::Providers, cx);

        dlg.providers_panel_for_test().clone()
    });

    visual_cx.run_until_parked();

    // 1. Create a custom ACP provider via wizard.
    panel.update(visual_cx, |panel, cx| {
        panel.create_acp_provider_for_test("gemini-cli", "My Gemini", cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                main_view
                    .state()
                    .read(cx)
                    .providers()
                    .iter()
                    .any(|p| p.name == "My Gemini")
            })
        })
        .await,
        "custom ACP provider must be persisted"
    );

    let created_id = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .providers()
            .iter()
            .find(|p| p.name == "My Gemini")
            .map(|p| p.id.clone())
    });

    let created_id = created_id.expect("custom ACP provider must be persisted");

    // 2. Import .env variables (discrete modal action) and verify immediate persistence + redaction.
    panel.update(visual_cx, |panel, cx| {
        panel.select_provider_for_test(created_id.clone(), cx);

        panel.import_dotenv_for_test(
            "export GEMINI_API_KEY=\"sk-gem-secret\"\nHTTP_PROXY=http://127.0.0.1:7890",
            cx,
        );
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                main_view
                    .state()
                    .read(cx)
                    .provider_by_id(&created_id)
                    .is_some_and(|p| p.env.iter().any(|entry| entry.name == "GEMINI_API_KEY"))
            })
        })
        .await,
        "imported dotenv vars must persist"
    );

    // Verify client-side state receives redacted secret immediately without manual Save.
    let saved_provider = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .provider_by_id(&created_id)
            .cloned()
            .expect("provider present")
    });

    let api_key_var = saved_provider
        .env
        .iter()
        .find(|entry| entry.name == "GEMINI_API_KEY")
        .expect("GEMINI_API_KEY saved immediately");

    assert!(api_key_var.sensitive);
    assert_eq!(api_key_var.redacted, Some(true));
    assert!(api_key_var.value.is_empty());

    // 3. Edit a text input (command) and verify it stays deferred until switching provider,
    //    then auto-saves on provider switch while preserving existing encrypted ciphertext.
    visual_cx.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.set_binary_path_input_for_test("gemini-custom-cmd", window, cx);
        });
    });

    visual_cx.run_until_parked();

    let before_switch_cmd = view.read_with(visual_cx, |main_view, cx| {
        match &main_view
            .state()
            .read(cx)
            .provider_by_id(&created_id)
            .expect("provider present")
            .options
        {
            ProviderOptions::Acp(opts) => opts.command.clone(),
            _ => String::new(),
        }
    });

    assert_ne!(
        before_switch_cmd, "gemini-custom-cmd",
        "text input edits must stay deferred while typing"
    );

    panel.update(visual_cx, |panel, cx| {
        panel.select_provider_for_test(ProviderId::from("claude"), cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                matches!(
                    main_view
                        .state()
                        .read(cx)
                        .provider_by_id(&created_id)
                        .map(|p| &p.options),
                    Some(ProviderOptions::Acp(opts)) if opts.command == "gemini-custom-cmd"
                )
            })
        })
        .await,
        "switching to another provider must auto-save pending text edits"
    );

    let after_switch_cmd = view.read_with(visual_cx, |main_view, cx| {
        match &main_view
            .state()
            .read(cx)
            .provider_by_id(&created_id)
            .expect("provider present")
            .options
        {
            ProviderOptions::Acp(opts) => opts.command.clone(),
            _ => String::new(),
        }
    });

    assert_eq!(
        after_switch_cmd, "gemini-custom-cmd",
        "switching to another provider must auto-save pending text edits"
    );

    // 4. Edit Display Name on Claude and verify switching Settings section auto-saves it.
    visual_cx.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.set_display_name_input_for_test("Claude Renamed", window, cx);
        });
    });

    visual_cx.run_until_parked();

    settings_dialog.update(visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::General, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                main_view
                    .state()
                    .read(cx)
                    .provider_by_id(&ProviderId::from("claude"))
                    .is_some_and(|p| p.name == "Claude Renamed")
            })
        })
        .await,
        "switching Settings section must auto-save pending text edits"
    );

    let claude_name_after_section = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .provider_by_id(&ProviderId::from("claude"))
            .expect("claude present")
            .name
            .clone()
    });

    assert_eq!(
        claude_name_after_section, "Claude Renamed",
        "switching Settings section must auto-save pending text edits"
    );

    // 5. Return to Providers, edit Claude executable path, and verify closing Settings auto-saves it.
    settings_dialog.update(visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::Providers, cx);
    });

    visual_cx.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.set_binary_path_input_for_test("/opt/bin/claude-custom", window, cx);
        });
    });

    visual_cx.run_until_parked();

    overlays.update(visual_cx, |overlays, cx| {
        overlays.dismiss_dialogs(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                matches!(
                    main_view
                        .state()
                        .read(cx)
                        .provider_by_id(&ProviderId::from("claude"))
                        .map(|p| &p.options),
                    Some(ProviderOptions::Claude(opts)) if opts.binary_path == "/opt/bin/claude-custom"
                )
            })
        })
        .await,
        "closing Settings dialog must auto-save pending text edits"
    );

    let claude_bin_after_close = view.read_with(visual_cx, |main_view, cx| {
        match &main_view
            .state()
            .read(cx)
            .provider_by_id(&ProviderId::from("claude"))
            .expect("claude present")
            .options
        {
            ProviderOptions::Claude(opts) => opts.binary_path.clone(),
            _ => String::new(),
        }
    });

    assert_eq!(
        claude_bin_after_close, "/opt/bin/claude-custom",
        "closing Settings dialog must auto-save pending text edits"
    );

    // 6. Reopen Settings, switch to Global Environment, import .env (immediate discrete save),
    //    edit a Global Env text value (deferred), then close the window to verify window-close flush.
    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });

    panel.update(visual_cx, |panel, cx| {
        panel.select_global_env_for_test(cx);
        panel.import_dotenv_for_test("SHARED_API_TOKEN=global-tok-99\nNO_PROXY=localhost", cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                main_view
                    .state()
                    .read(cx)
                    .global_env()
                    .iter()
                    .any(|entry| entry.name == "NO_PROXY" && entry.value == "localhost")
            })
        })
        .await,
        "global env dotenv import must persist"
    );

    visual_cx.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.set_global_env_row_value_for_test("NO_PROXY", "localhost,127.0.0.1", window, cx);
        });
    });

    visual_cx.run_until_parked();

    let no_proxy_before_close = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .global_env()
            .iter()
            .find(|entry| entry.name == "NO_PROXY")
            .map(|entry| entry.value.clone())
    });

    assert_eq!(
        no_proxy_before_close.as_deref(),
        Some("localhost"),
        "global env text edit must stay deferred while typing"
    );

    // Closing the window triggers on_window_closed (and releases panel entities) to flush pending edits.
    visual_cx.update(|window, _| {
        window.remove_window();
    });

    drop(panel);

    let bridge_for_flush =
        view.read_with(visual_cx, |mv, cx| mv.state().read(cx).runtime().clone());

    drop(settings_dialog);
    drop(overlays);
    drop(view);

    cx.run_until_parked();

    bridge_for_flush.flush_db().await;

    // 7. Reopen SQLite + secret.key from disk and verify everything survived & decrypts.
    let reopened = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("reopen bridge");
    let hydrated = reopened.hydrate_initial_state().expect("rehydrate");

    let persisted_gemini = hydrated
        .providers
        .iter()
        .find(|p| p.id == created_id)
        .expect("custom provider survived restart");

    assert_eq!(persisted_gemini.name, "My Gemini");
    assert_eq!(persisted_gemini.ty(), ProviderType::Acp);

    let persisted_key = persisted_gemini
        .env
        .iter()
        .find(|entry| entry.name == "GEMINI_API_KEY")
        .expect("secret metadata survived");

    assert_eq!(persisted_key.redacted, Some(true));
    assert!(persisted_key.value.is_empty());

    let persisted_claude = hydrated
        .providers
        .iter()
        .find(|p| p.id == ProviderId::from("claude"))
        .expect("claude survived restart");

    assert_eq!(persisted_claude.name, "Claude Renamed");

    let persisted_global_token = hydrated
        .global_env
        .iter()
        .find(|entry| entry.name == "SHARED_API_TOKEN")
        .expect("global secret survived");

    assert_eq!(persisted_global_token.redacted, Some(true));
    assert!(persisted_global_token.value.is_empty());

    let persisted_no_proxy = hydrated
        .global_env
        .iter()
        .find(|entry| entry.name == "NO_PROXY")
        .expect("global NO_PROXY survived window close");

    assert_eq!(
        persisted_no_proxy.value, "localhost,127.0.0.1",
        "closing window must flush pending Global Env text edit"
    );
}

#[gpui::test]
async fn settings_providers_enable_guard_default_reassignment_reset_and_delete(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    // Disabling the current default provider automatically reassigns default_provider_id.
    let initial_default = store.read_with(visual_cx, |s, _| s.default_provider_id().clone());

    let disable_task = store.update(visual_cx, |s, cx| {
        s.set_provider_enabled(&initial_default, false, cx)
    });

    disable_task
        .await
        .expect("disable default when others are enabled");

    let reassigned = store.read_with(visual_cx, |s, _| s.default_provider_id().clone());

    assert_ne!(reassigned, initial_default);

    // Disable two more built-ins so only one remains enabled.
    let all_ids: Vec<ProviderId> = store.read_with(visual_cx, |s, _| {
        s.providers().iter().map(|p| p.id.clone()).collect()
    });

    let mut enabled_remaining: Vec<ProviderId> = all_ids
        .into_iter()
        .filter(|id| id != &initial_default)
        .collect();

    let last_enabled = enabled_remaining.pop().expect("at least one remaining");

    for id in enabled_remaining {
        let disable_task = store.update(visual_cx, |s, cx| s.set_provider_enabled(&id, false, cx));

        disable_task.await.expect("disable secondary provider");
    }

    // Disabling the final enabled provider must be rejected.
    let disable_last_err = store
        .update(visual_cx, |s, cx| {
            s.set_provider_enabled(&last_enabled, false, cx)
        })
        .await;

    assert!(
        disable_last_err.is_err(),
        "must not disable the last enabled provider"
    );

    // Built-in providers cannot be deleted, but can be reset to defaults.
    let delete_builtin_err = store.update(visual_cx, |s, cx| {
        s.delete_provider(&ProviderId::from("claude"), cx)
    });

    assert!(delete_builtin_err.is_err());

    let mut modified_claude = store.read_with(visual_cx, |s, _| {
        s.provider_by_id(&ProviderId::from("claude"))
            .cloned()
            .expect("claude")
    });

    modified_claude.name = "Custom Claude".to_string();
    modified_claude.enabled = true;

    store
        .update(visual_cx, |s, cx| s.save_provider(modified_claude, cx))
        .await
        .expect("save modified");

    let restored = store.update(visual_cx, |s, cx| {
        s.reset_builtin_provider(&ProviderId::from("claude"), cx)
            .expect("reset built-in")
    });

    assert_eq!(restored.name, "Claude Code");
    assert!(restored.enabled);
}

struct RecordingPrestartClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    call_log: Arc<Mutex<Vec<String>>>,
    turn_release: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
    options: Arc<Mutex<Vec<ChatConfigOption>>>,
}

impl TestAgentClient for RecordingPrestartClient {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
        Box::pin(async {
            Ok(InitializeOutcome {
                agent_name: Some("Mock Claude".to_string()),
                agent_version: None,
                capabilities: ClientCapabilities {
                    supports_images: true,
                    ..ClientCapabilities::default()
                },
            })
        })
    }

    fn start_chat(
        &self,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        let initial_options = self.options.lock().clone();

        Box::pin(async move {
            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from("ext-prestart-1"),
                config_options: initial_options,
                commands: Vec::new(),
            })
        })
    }

    fn load_chat(
        &self,
        _external_chat_id: ExternalChatId,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async { Err(ChatError::unsupported("load not supported")) })
    }

    fn resume_chat(
        &self,
        _external_chat_id: ExternalChatId,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async { Err(ChatError::unsupported("resume not supported")) })
    }

    fn fork_chat(
        &self,
        _source_external_chat_id: ExternalChatId,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async { Err(ChatError::unsupported("fork not supported")) })
    }

    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let call_log = Arc::clone(&self.call_log);
        let tx = self.events_tx.clone();
        let release_rx = self.turn_release.lock().take();

        Box::pin(async move {
            call_log
                .lock()
                .push(format!("send_prompt:{}", submission.text));

            let _ = tx.send(ClientEvent::AssistantTextDelta {
                delta: "Working on request...".to_string(),
            });

            if let Some(rx) = release_rx {
                let _ = rx.await;
            }

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }

    fn set_mode(
        &self,
        _external_chat_id: ExternalChatId,
        mode_id: String,
    ) -> BoxFuture<'_, Result<(), ChatError>> {
        let call_log = Arc::clone(&self.call_log);
        let options = Arc::clone(&self.options);
        let tx = self.events_tx.clone();

        Box::pin(async move {
            call_log.lock().push(format!("set_mode:{mode_id}"));

            for opt in options.lock().iter_mut() {
                if opt.id == "mode" {
                    opt.current_value = mode_id.clone();
                }
            }

            let _ = tx.send(ClientEvent::ModeChanged { mode_id });

            Ok(())
        })
    }

    fn set_config_option(
        &self,
        _external_chat_id: ExternalChatId,
        config_id: String,
        value: String,
    ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
        let call_log = Arc::clone(&self.call_log);
        let options = Arc::clone(&self.options);

        Box::pin(async move {
            call_log
                .lock()
                .push(format!("set_config:{config_id}={value}"));

            let mut guard = options.lock();

            for opt in guard.iter_mut() {
                if opt.id == config_id {
                    opt.current_value = value.clone();
                }
            }

            Ok(guard.clone())
        })
    }
}

#[gpui::test]
async fn new_chat_shows_prestart_selectors_queues_options_and_locks_mode_while_working(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("prestart-repo");

    fs::create_dir_all(&workspace_dir).expect("create workspace dir");

    let call_log = Arc::new(Mutex::new(Vec::new()));
    let (release_tx, release_rx) = oneshot::channel::<()>();

    let live_initial_options = vec![
        ChatConfigOption::select(
            "mode",
            "Mode",
            "auto",
            vec![
                ConfigSelectOption::new("auto", "Auto"),
                ConfigSelectOption::new("plan", "Plan"),
            ],
        ),
        ChatConfigOption::select(
            "model",
            "Model",
            "claude-sonnet-4",
            vec![
                ConfigSelectOption::new("claude-sonnet-4", "Claude Sonnet 4"),
                ConfigSelectOption::new("claude-opus-4", "Claude Opus 4"),
            ],
        ),
        ChatConfigOption::select(
            "thought_level",
            "Effort",
            "high",
            vec![
                ConfigSelectOption::new("high", "High"),
                ConfigSelectOption::new("max", "Max"),
            ],
        ),
    ];

    let call_log_for_factory = Arc::clone(&call_log);
    let turn_release_for_factory = Arc::new(Mutex::new(Some(release_rx)));

    let factory = simple_client_factory(move |events_tx| RecordingPrestartClient {
        events_tx,
        call_log: Arc::clone(&call_log_for_factory),
        turn_release: Arc::clone(&turn_release_for_factory),
        options: Arc::new(Mutex::new(live_initial_options.clone())),
    });

    let bridge = AppRuntime::open_in_memory_with_factory(temp_dir.path(), Some(factory))
        .expect("open bridge with recording factory");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let (store, composer) = view.read_with(visual_cx, |main_view, cx| {
        (
            main_view.state().clone(),
            main_view.workspace_view().read(cx).composer_view().clone(),
        )
    });

    let ws_id = store.update(visual_cx, |s, cx| {
        s.set_provider_discovered_models(
            ProviderId::from("claude"),
            vec![
                DiscoveredProviderModel {
                    slug: "claude-sonnet-4".to_string(),
                    name: "Claude Sonnet 4".to_string(),
                    description: None,
                    is_default: Some(true),
                    options: Some(vec![ModelOptionDescriptor::Select {
                        id: "thought_level".to_string(),
                        label: "Effort".to_string(),
                        description: None,
                        choices: vec![
                            ModelOptionChoice {
                                value: "low".to_string(),
                                label: "Low".to_string(),
                                description: None,
                                is_default: None,
                            },
                            ModelOptionChoice {
                                value: "high".to_string(),
                                label: "High".to_string(),
                                description: None,
                                is_default: Some(true),
                            },
                        ],
                    }]),
                },
                DiscoveredProviderModel {
                    slug: "claude-opus-4".to_string(),
                    name: "Claude Opus 4".to_string(),
                    description: None,
                    is_default: None,
                    options: Some(vec![ModelOptionDescriptor::Select {
                        id: "thought_level".to_string(),
                        label: "Effort".to_string(),
                        description: None,
                        choices: vec![
                            ModelOptionChoice {
                                value: "high".to_string(),
                                label: "High".to_string(),
                                description: None,
                                is_default: Some(true),
                            },
                            ModelOptionChoice {
                                value: "max".to_string(),
                                label: "Max".to_string(),
                                description: None,
                                is_default: None,
                            },
                        ],
                    }]),
                },
            ],
            cx,
        );

        let ws = s
            .add_workspace(workspace_dir.to_string_lossy().into_owned(), None, cx)
            .expect("add workspace");

        ws.id
    });

    let chat_id = store
        .update(visual_cx, |s, cx| {
            s.create_chat(Some(ws_id), Some(ProviderId::from("claude")), None, cx)
                .expect("create new chat")
        })
        .chat_id;

    visual_cx.run_until_parked();

    // Before the provider launches, both Mode (with Full access) and Model selectors render immediately.
    assert!(!bridge.is_chat_live(&chat_id));

    let mode_bounds = visual_cx
        .debug_bounds("composer-cfg-mode")
        .expect("permission mode selector must render immediately on new chat");

    let model_bounds = visual_cx
        .debug_bounds("composer-model-select")
        .expect("model selector must render immediately on new chat");

    assert!(mode_bounds.origin.x < model_bounds.origin.x);

    let has_full_access = composer.read_with(visual_cx, |c, _| {
        c.session_config_options_for_test()
            .iter()
            .find(|opt| opt.id == "mode")
            .is_some_and(|opt| {
                opt.options
                    .iter()
                    .any(|choice| choice.value == "full-access")
            })
    });

    assert!(
        has_full_access,
        "Full access must be available by default in the permission selector"
    );

    // Pre-start Mode, Model, and Effort selections update composer state without launching the provider.
    composer.update(visual_cx, |_composer, cx| {
        cx.emit(ComposerEvent::SetMode("plan".to_string()));

        cx.emit(ComposerEvent::SetConfigOption {
            config_id: "model".to_string(),
            value: "claude-opus-4".to_string(),
        });

        cx.emit(ComposerEvent::SetConfigOption {
            config_id: "thought_level".to_string(),
            value: "max".to_string(),
        });
    });

    visual_cx.run_until_parked();

    assert!(
        call_log.lock().is_empty(),
        "provider must not be started just from queuing pre-start options"
    );

    let queued_snapshot: Vec<(String, String)> = composer.read_with(visual_cx, |c, _| {
        c.session_config_options_for_test()
            .iter()
            .map(|opt| (opt.id.clone(), opt.current_value.clone()))
            .collect()
    });

    assert!(queued_snapshot.contains(&("mode".to_string(), "plan".to_string())));
    assert!(queued_snapshot.contains(&("model".to_string(), "claude-opus-4".to_string())));
    assert!(queued_snapshot.contains(&("thought_level".to_string(), "max".to_string())));

    // First prompt starts the provider, flushes queued options in order, then sends the prompt.
    composer.update(visual_cx, |_composer, cx| {
        cx.emit(ComposerEvent::SubmitPrompt {
            text: "hello".to_string(),
            attachments: Vec::new(),
            references: Vec::new(),
            steer: false,
        });
    });

    wait_until(visual_cx, 80, 10, |_visual_cx| {
        call_log
            .lock()
            .iter()
            .any(|entry| entry == "send_prompt:hello")
    })
    .await;

    assert_eq!(
        *call_log.lock(),
        vec![
            "set_mode:plan".to_string(),
            "set_config:model=claude-opus-4".to_string(),
            "set_config:thought_level=max".to_string(),
            "send_prompt:hello".to_string(),
        ],
        "queued options must flush in mode -> model -> thought_level order before first prompt"
    );

    // While a turn is active, Mode dropdown clicks and runtime set_mode calls are blocked.
    for _ in 0..40 {
        visual_cx.run_until_parked();

        let phase = store.read_with(visual_cx, |s, _| s.active_chat().map(|chat| chat.phase));

        if phase == Some(ChatPhase::Prompting) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    let working_mode_bounds = visual_cx
        .debug_bounds("composer-cfg-mode")
        .expect("mode selector remains visible while disabled");

    visual_cx.simulate_mouse_down(
        working_mode_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        working_mode_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    assert!(
        !composer.read_with(visual_cx, |c, _| c.is_mode_dropdown_open_for_test()),
        "permission mode dropdown must stay closed while agent is working"
    );

    let live_runtime = bridge.chat_runtime().expect("live runtime");

    let busy_set_mode_result = visual_cx
        .update(|_window, cx| {
            let rt = live_runtime.clone();
            let id = chat_id.clone();

            Tokio::spawn(
                cx,
                async move { rt.set_mode(&id, "auto".to_string()).await },
            )
        })
        .await
        .expect("tokio join");

    assert!(
        busy_set_mode_result.is_err(),
        "runtime set_mode must reject mode changes while the agent is working"
    );

    // Releasing the turn restores Ready state and unlocks the Mode selector again.
    let _ = release_tx.send(());

    for _ in 0..80 {
        visual_cx.run_until_parked();

        let phase = store.read_with(visual_cx, |s, _| s.active_chat().map(|chat| chat.phase));

        if phase == Some(ChatPhase::Ready) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    let ready_mode_bounds = visual_cx
        .debug_bounds("composer-cfg-mode")
        .expect("mode selector after turn completion");

    visual_cx.simulate_mouse_down(
        ready_mode_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        ready_mode_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    assert!(
        composer.read_with(visual_cx, |c, _| c.is_mode_dropdown_open_for_test()),
        "permission mode dropdown must unlock after turn completes"
    );
}

#[test]
fn permission_mode_highlight_matches_only_full_access() {
    use nmd_chat::drivers::is_elevated_permission_mode;

    assert!(is_elevated_permission_mode(
        "full-access",
        Some("Full access")
    ));
    assert!(is_elevated_permission_mode(
        "danger-full-access",
        Some("Full Access")
    ));
    assert!(is_elevated_permission_mode("bypassPermissions", None));
    assert!(is_elevated_permission_mode(
        "custom-id",
        Some("Full access")
    ));

    for (value, label) in [
        ("auto", Some("Auto")),
        ("default", Some("Ask")),
        ("ask", Some("Ask")),
        ("acceptEdits", Some("Accept edits")),
        ("plan", Some("Plan")),
        ("dontAsk", Some("Don't ask")),
        ("workspace-write", Some("Workspace Write")),
        ("read-only", Some("Read Only")),
    ] {
        assert!(
            !is_elevated_permission_mode(value, label),
            "mode ({value}, {label:?}) must render with normal text color"
        );
    }
}

#[gpui::test]
async fn transcript_images_render_across_all_four_sources_and_open_lightbox(
    cx: &mut TestAppContext,
) {
    use nmd_base::id::ToolCallId;
    use nmd_chat_ui::clear_image_cache;
    use nmd_protocol::chat::{AssistantMessageItem, ToolCallItem, ToolCallStatus, ToolCallType};

    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");

    fs::write(project_dir.path().join("diagram.png"), TINY_PNG).expect("write diagram.png");

    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let blob_user_1 = bridge
        .store_image_blob(TINY_PNG, "image/png")
        .expect("store user blob 1");

    // Distinct valid 1x1 PNG (slightly different chunk order/bytes via red pixel) for gallery index 2.
    let mut second_png = Vec::new();

    {
        use std::io::Cursor;

        let mut img_buf = image::RgbaImage::new(2, 2);

        for pixel in img_buf.pixels_mut() {
            *pixel = image::Rgba([220, 40, 40, 255]);
        }

        let mut cursor = Cursor::new(&mut second_png);

        image::DynamicImage::ImageRgba8(img_buf)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .expect("encode second png");
    }

    let blob_user_2 = bridge
        .store_image_blob(&second_png, "image/png")
        .expect("store user blob 2");

    let blob_assistant = bridge
        .store_image_blob(&second_png, "image/png")
        .expect("store assistant blob");

    let blob_tool = bridge
        .store_image_blob(TINY_PNG, "image/png")
        .expect("store tool blob");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    visual_cx.update(|_window, cx| clear_image_cache(cx));

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws_id = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            project_dir.path().to_string_lossy().to_string(),
            Some("ImageWS".to_string()),
            cx,
        )
        .expect("add workspace")
        .id
    });

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(Some(ws_id), Some(ProviderId::from("claude")), None, cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat view")
    });

    let snapshot = ChatSnapshot {
        chat_id: chat.chat_id.clone(),
        cursor: ViewCursor {
            revision: 1,
            start_index: 0,
            end_index: 3,
            total_items: 3,
        },
        items: vec![
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-img"),
                turn: 1,
                text: "Check these screenshots".to_string(),
                attachments: vec![blob_user_1, blob_user_2],
                references: None,
                created_at_ms: 1_700_000_000_000,
            })),
            TranscriptItem::ToolCall(Box::new(ToolCallItem {
                id: TranscriptItemId::from("tc-img"),
                turn: 1,
                tool_call_id: ToolCallId::from("call-shot"),
                name: "screenshot".to_string(),
                title: "Capture screenshot".to_string(),
                tool_type: ToolCallType::Other,
                status: ToolCallStatus::Completed,
                input_text: None,
                output_text: None,
                exit_code: None,
                locations: Vec::new(),
                diffs: None,
                images: Some(vec![blob_tool]),
                html_render: None,
                created_at_ms: 1_700_000_001_000,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a-img"),
                turn: 1,
                text: "Local preview:\n\n![Local Diagram](./diagram.png)\n\n![External Pic](https://example.com/pic.png)".to_string(),
                images: Some(vec![blob_assistant]),
                async_questions: None,
                streaming: false,
                created_at_ms: 1_700_000_002_000,
            })),
        ],
        slots: ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        },
    };

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(snapshot, cx);
    });

    for _ in 0..40 {
        visual_cx.run_until_parked();

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;

        if visual_cx.debug_bounds("user-u-img-att-img-0").is_some()
            && visual_cx
                .debug_bounds("assistant-a-img-resp-inline-img-0")
                .is_some()
        {
            break;
        }
    }

    let user_thumb_bounds = visual_cx
        .debug_bounds("user-u-img-att-img-0")
        .expect("user attachment thumbnail 0 must render");

    assert!(
        visual_cx.debug_bounds("user-u-img-att-img-1").is_some(),
        "second user attachment thumbnail must render"
    );
    assert!(
        visual_cx
            .debug_bounds("assistant-a-img-resp-inline-img-0")
            .is_some(),
        "assistant response image must render"
    );
    assert!(
        visual_cx
            .debug_bounds("assistant-a-img-md-img-1-inline-img-0")
            .is_some(),
        "markdown local image must render"
    );
    assert!(
        visual_cx
            .debug_bounds("assistant-a-img-ext-img-2")
            .is_some(),
        "markdown external image must render as safe link card"
    );

    // Click first user thumbnail to open multi-image lightbox.
    visual_cx.simulate_mouse_down(
        user_thumb_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        user_thumb_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    let lightbox = view.read_with(visual_cx, |v, _| v.image_lightbox().clone());

    wait_until(visual_cx, 60, 10, |visual_cx| {
        lightbox.read_with(visual_cx, |lb, _| lb.is_ready())
    })
    .await;

    assert!(
        visual_cx.debug_bounds("image-lightbox-dialog").is_some(),
        "lightbox modal must open on thumbnail click"
    );
    assert!(
        visual_cx.debug_bounds("lightbox-counter").is_some(),
        "multi-image gallery must show counter"
    );
    assert!(
        visual_cx.debug_bounds("lightbox-open-file").is_some(),
        "lightbox header must show open source file button"
    );
    assert!(
        visual_cx.debug_bounds("lightbox-reveal-file").is_some(),
        "lightbox header must show reveal file button"
    );
    assert!(
        visual_cx.debug_bounds("lightbox-controls-hint").is_some(),
        "lightbox must render bottom keyboard shortcut hint bar"
    );
    assert!(
        lightbox.read_with(visual_cx, |lb, _| lb.is_ready() && lb.image_count() == 2),
        "lightbox must decode full image for 2-item gallery"
    );

    // Navigate gallery and zoom/reset.
    lightbox.update(visual_cx, |lb, cx| {
        lb.select_next(cx);
        lb.zoom_in(cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(lightbox.read_with(visual_cx, |lb, _| lb.current_index()), 1);
    assert!(lightbox.read_with(visual_cx, |lb, _| lb.scale() > 1.1));

    lightbox.update(visual_cx, |lb, cx| lb.reset_zoom(cx));

    assert!((lightbox.read_with(visual_cx, |lb, _| lb.scale()) - 1.0).abs() < 0.01);

    // Dismiss via Escape key and verify cleanup.
    visual_cx.simulate_keystrokes("escape");

    for _ in 0..30 {
        visual_cx.run_until_parked();

        let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());

        if !overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_mounted()) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(20))
            .await;
    }

    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());

    assert!(!overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_open()));
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_mounted()));
    assert_eq!(lightbox.read_with(visual_cx, |lb, _| lb.image_count()), 0);
}

#[gpui::test]
async fn dismissing_image_lightbox_via_blank_backdrop_never_selects_transcript_text(
    cx: &mut TestAppContext,
) {
    use nmd_chat_ui::clear_image_cache;
    use nmd_protocol::chat::AssistantMessageItem;

    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");

    fs::write(project_dir.path().join("diagram.png"), TINY_PNG).expect("write diagram.png");

    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let blob_user = bridge
        .store_image_blob(TINY_PNG, "image/png")
        .expect("store user blob");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    visual_cx.update(|_window, cx| clear_image_cache(cx));

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws_id = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            project_dir.path().to_string_lossy().to_string(),
            Some("LightboxSelectionWS".to_string()),
            cx,
        )
        .expect("add workspace")
        .id
    });

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(Some(ws_id), Some(ProviderId::from("claude")), None, cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat view")
    });

    let snapshot = ChatSnapshot {
        chat_id: chat.chat_id.clone(),
        cursor: ViewCursor {
            revision: 1,
            start_index: 0,
            end_index: 2,
            total_items: 2,
        },
        items: vec![
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-lb-sel"),
                turn: 1,
                text: "Preview this image".to_string(),
                attachments: vec![blob_user],
                references: None,
                created_at_ms: 1_700_000_000_000,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a-lb-sel"),
                turn: 1,
                text: concat!(
                    "Intro text above image.\n\n",
                    "![Local Diagram](./diagram.png)\n\n",
                    "First paragraph directly below the image that must stay unselected.\n\n",
                    "Second paragraph further down in the message stream."
                )
                .to_string(),
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: 1_700_000_001_000,
            })),
        ],
        slots: ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        },
    };

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(snapshot, cx);
    });

    wait_until(visual_cx, 60, 10, |visual_cx| {
        visual_cx
            .debug_bounds("assistant-a-lb-sel-md-img-1-inline-img-0")
            .is_some()
            && visual_cx.debug_bounds("user-u-lb-sel-att-img-0").is_some()
    })
    .await;

    let inline_img_bounds = visual_cx
        .debug_bounds("assistant-a-lb-sel-md-img-1-inline-img-0")
        .expect("inline markdown image bounds");

    let user_thumb_bounds = visual_cx
        .debug_bounds("user-u-lb-sel-att-img-0")
        .expect("user attachment thumbnail bounds");

    let lightbox = view.read_with(visual_cx, |v, _| v.image_lightbox().clone());
    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());

    for (label, target_pos, flush_between_backdrop_down_and_up) in [
        (
            "inline image (delayed backdrop up)",
            inline_img_bounds.center(),
            true,
        ),
        (
            "user thumbnail (immediate backdrop up)",
            user_thumb_bounds.center(),
            false,
        ),
    ] {
        // Click image to open lightbox.
        visual_cx.simulate_mouse_down(target_pos, MouseButton::Left, Modifiers::none());
        visual_cx.run_until_parked();
        visual_cx.simulate_mouse_up(target_pos, MouseButton::Left, Modifiers::none());

        wait_until(visual_cx, 60, 10, |visual_cx| {
            lightbox.read_with(visual_cx, |lb, _| lb.is_ready())
                && visual_cx.debug_bounds("image-lightbox-dialog").is_some()
        })
        .await;

        let dialog_bounds = visual_cx
            .debug_bounds("image-lightbox-dialog")
            .expect("lightbox dialog bounds");

        // Click the blank backdrop margin below the lightbox dialog.
        let backdrop_blank_pos = point(dialog_bounds.center().x, dialog_bounds.bottom() + px(12.0));

        visual_cx.simulate_mouse_down(backdrop_blank_pos, MouseButton::Left, Modifiers::none());

        if flush_between_backdrop_down_and_up {
            visual_cx.run_until_parked();
        }

        visual_cx.simulate_mouse_up(backdrop_blank_pos, MouseButton::Left, Modifiers::none());
        visual_cx.run_until_parked();

        assert!(
            !overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_open()),
            "{label}: clicking blank backdrop must close lightbox"
        );

        assert_eq!(
            chat_view.read_with(visual_cx, |p, _| p.selected_text()),
            "",
            "{label}: dismissing lightbox via blank backdrop must not select text beneath image"
        );

        // Wait for exit transition to unmount before next iteration.
        for _ in 0..30 {
            visual_cx.run_until_parked();

            if !overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_mounted()) {
                break;
            }

            visual_cx
                .background_executor
                .timer(Duration::from_millis(20))
                .await;
        }
    }
}

#[gpui::test]
async fn mermaid_diagrams_render_toggle_fallback_and_open_lightbox(cx: &mut TestAppContext) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    visual_cx.update(|_window, cx| clear_mermaid_cache(cx));

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws_id = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            project_dir.path().to_string_lossy().to_string(),
            Some("MermaidWS".to_string()),
            cx,
        )
        .expect("add workspace")
        .id
    });

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(Some(ws_id), Some(ProviderId::from("claude")), None, cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat view")
    });

    // Unclosed mermaid fence during streaming must remain plain code and skip diagram rendering.
    let streaming_snapshot = ChatSnapshot {
        chat_id: chat.chat_id.clone(),
        cursor: ViewCursor {
            revision: 1,
            start_index: 0,
            end_index: 1,
            total_items: 1,
        },
        items: vec![TranscriptItem::AssistantMessage(Box::new(
            AssistantMessageItem {
                id: TranscriptItemId::from("a-mmd"),
                turn: 1,
                text: "```mermaid\nflowchart LR\n  A[输入] --> B[渲染]".to_string(),
                images: None,
                async_questions: None,
                streaming: true,
                created_at_ms: 1_700_000_000_000,
            },
        ))],
        slots: ViewSlots {
            phase: ChatPhase::Prompting,
            ..ViewSlots::default()
        },
    };

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(streaming_snapshot, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("assistant-a-mmd-mermaid-card-0")
            .is_none(),
        "streaming unclosed mermaid block must stay plain code"
    );

    // Finalized message containing one valid CJK flowchart and one invalid mermaid block.
    let final_snapshot = ChatSnapshot {
        chat_id: chat.chat_id.clone(),
        cursor: ViewCursor {
            revision: 2,
            start_index: 0,
            end_index: 1,
            total_items: 1,
        },
        items: vec![TranscriptItem::AssistantMessage(Box::new(
            AssistantMessageItem {
                id: TranscriptItemId::from("a-mmd"),
                turn: 1,
                text: concat!(
                    "```mermaid\nflowchart LR\n  A[用户输入] --> B[后台渲染]\n```\n\n",
                    "```mermaid\nnot_a_real_diagram_kind_xyz\n  ??? -> !!!\n```"
                )
                .to_string(),
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: 1_700_000_000_000,
            },
        ))],
        slots: ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        },
    };

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(final_snapshot, cx);
    });

    wait_until(visual_cx, 80, 15, |visual_cx| {
        visual_cx
            .debug_bounds("assistant-a-mmd-mermaid-img-0")
            .is_some()
            && visual_cx
                .debug_bounds("assistant-a-mmd-mermaid-fallback-1")
                .is_some()
    })
    .await;

    assert!(
        visual_cx
            .debug_bounds("assistant-a-mmd-mermaid-card-0")
            .is_some(),
        "valid mermaid diagram card must render"
    );
    assert!(
        visual_cx
            .debug_bounds("assistant-a-mmd-mermaid-img-0")
            .is_some(),
        "valid mermaid diagram raster image must render"
    );
    assert!(
        visual_cx
            .debug_bounds("assistant-a-mmd-mermaid-fallback-1")
            .is_some(),
        "invalid mermaid syntax must fall back to highlighted code with notice banner"
    );

    // Toggle valid diagram card to Code mode and verify diagram image unmounts.
    click_debug(visual_cx, "assistant-a-mmd-mermaid-code-tab-0");

    assert!(
        visual_cx
            .debug_bounds("assistant-a-mmd-mermaid-img-0")
            .is_none(),
        "switching to Code mode must unmount diagram image"
    );

    // Toggle back to Diagram mode and verify immediate cache hit.
    click_debug(visual_cx, "assistant-a-mmd-mermaid-diagram-tab-0");

    let stage_bounds = visual_cx
        .debug_bounds("assistant-a-mmd-mermaid-img-0")
        .expect("mermaid diagram image must reappear from cache");

    // Click diagram to open unified Lightbox in Mermaid mode.
    visual_cx.simulate_click(stage_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    let lightbox = view.read_with(visual_cx, |v, _| v.image_lightbox().clone());

    assert!(
        visual_cx.debug_bounds("image-lightbox-dialog").is_some(),
        "mermaid lightbox dialog must open"
    );
    assert!(
        visual_cx.debug_bounds("lightbox-copy-source").is_some(),
        "mermaid lightbox must expose copy source button"
    );
    assert!(lightbox.read_with(visual_cx, |lb, _| lb.is_mermaid()));
    assert_eq!(
        lightbox.read_with(visual_cx, |lb, _| lb.mermaid_raster_tier()),
        Some(1.0)
    );

    // Zoom past 1.25x and wait for 150ms debounced 2x vector re-rasterization.
    lightbox.update(visual_cx, |lb, cx| {
        lb.zoom_in(cx);
        lb.zoom_in(cx);
    });

    wait_until(visual_cx, 40, 25, |visual_cx| {
        lightbox.read_with(visual_cx, |lb, _| lb.mermaid_raster_tier()) == Some(2.0)
    })
    .await;

    assert_eq!(
        lightbox.read_with(visual_cx, |lb, _| lb.mermaid_raster_tier()),
        Some(2.0),
        "zooming past 1.25x must upgrade mermaid vector raster tier to 2x"
    );

    // Dismiss via Escape and verify cleanup.
    visual_cx.simulate_keystrokes("escape");

    for _ in 0..30 {
        visual_cx.run_until_parked();

        let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());

        if !overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_mounted()) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(20))
            .await;
    }

    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());

    assert!(!overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_open()));
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_mounted()));
    assert!(!lightbox.read_with(visual_cx, |lb, _| lb.is_mermaid()));

    visual_cx.update(|_window, cx| clear_mermaid_cache(cx));
}

#[gpui::test]
async fn fork_from_historical_turn_confirms_truncates_and_sends_handoff_context(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    let captured = Arc::new(Mutex::new(Vec::new()));

    let bridge = AppRuntime::open_in_memory_with_factory(
        data_dir.path(),
        Some(mock_capture_factory(Arc::clone(&captured))),
    )
    .expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            project_dir.path().to_string_lossy().to_string(),
            Some("ForkWS".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let source_chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(ws.id.clone()),
            None,
            Some("Architecture Plan".to_string()),
            cx,
        )
        .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);

        (
            ws_view.active_chat_view().expect("active chat view"),
            ws_view.composer_view().clone(),
        )
    });

    // Run 2 real completed turns through ChatRuntime + Composer.
    for (expected_footers, prompt) in [
        (1usize, "First turn architecture question"),
        (2usize, "Second turn deep dive excluded"),
    ] {
        composer.update_in(visual_cx, |composer, window, cx| {
            composer.set_draft_text(prompt, window, cx);
            composer.submit_current(window, cx);
        });

        for _ in 0..120 {
            visual_cx.run_until_parked();

            let footer_count = chat_view.read_with(visual_cx, |pane, _| {
                pane.rows()
                    .iter()
                    .filter(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                    .count()
            });

            if footer_count >= expected_footers {
                break;
            }

            visual_cx
                .background_executor
                .timer(Duration::from_millis(15))
                .await;
        }
    }

    visual_cx.run_until_parked();

    let turn_1_footer_key = chat_view.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::TurnFooter(footer) if footer.turn == 1 => Some(footer.key.clone()),
                _ => None,
            })
            .expect("turn 1 footer row")
    });

    // Hover Turn 1 so its quick-action bar fades in and click its Fork button.
    assert_eq!(turn_1_footer_key.as_ref(), "turn-footer-1");

    chat_view.update(visual_cx, |pane, cx| {
        pane.set_message_row_hover(
            turn_1_footer_key.clone(),
            MessageActionTarget::AgentTurn(1),
            true,
            cx,
        );
    });

    wait_until(visual_cx, 40, 16, |visual_cx| {
        visual_cx.debug_bounds("turn-fork:turn-footer-1").is_some()
    })
    .await;

    click_debug_no_park(visual_cx, "turn-fork:turn-footer-1");

    visual_cx.run_until_parked();

    let cancel_bounds = visual_cx
        .debug_bounds("confirm-cancel:confirm-fork-turn")
        .expect("fork confirm cancel button");

    assert!(
        visual_cx
            .debug_bounds("confirm-ok:confirm-fork-turn")
            .is_some(),
        "fork confirm dialog must appear"
    );

    // Cancelling must leave the chat list unchanged.
    visual_cx.simulate_click(cancel_bounds.center(), Modifiers::none());

    wait_until(visual_cx, 20, 20, |visual_cx| {
        visual_cx
            .debug_bounds("confirm-ok:confirm-fork-turn")
            .is_none()
    })
    .await;

    assert_eq!(store.read_with(visual_cx, |s, _| s.chats().len()), 1);

    // Re-hover Turn 1 (clicking Cancel moved pointer away) and confirm Fork from Turn 1.
    chat_view.update(visual_cx, |pane, cx| {
        pane.set_message_row_hover(
            turn_1_footer_key.clone(),
            MessageActionTarget::AgentTurn(1),
            true,
            cx,
        );
    });

    wait_until(visual_cx, 40, 16, |visual_cx| {
        visual_cx.debug_bounds("turn-fork:turn-footer-1").is_some()
    })
    .await;

    click_debug(visual_cx, "turn-fork:turn-footer-1");

    click_debug(visual_cx, "confirm-ok:confirm-fork-turn");

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.active_chat_id()
                    .is_some_and(|id| id != &source_chat.chat_id)
            })
        })
        .await,
        "confirming fork from turn should switch to forked chat"
    );

    let forked_chat_id = store
        .read_with(visual_cx, |s, _| s.active_chat_id().cloned())
        .expect("active forked chat id");

    assert_ne!(forked_chat_id, source_chat.chat_id);
    assert_eq!(store.read_with(visual_cx, |s, _| s.chats().len()), 2);

    let forked_summary = store
        .read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|c| c.chat_id == forked_chat_id)
                .cloned()
        })
        .expect("forked chat summary");

    assert_eq!(forked_summary.title, "Architecture Plan (Fork #1)");
    assert_eq!(
        forked_summary.parent_chat_id,
        Some(source_chat.chat_id.clone())
    );
    assert_eq!(forked_summary.forked_from_turn, Some(1));
    assert!(forked_summary.forked_from_item_id.is_some());

    let forked_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("forked active chat view")
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            forked_view.read_with(vcx, |pane, _| !pane.items().is_empty())
        })
        .await,
        "forked chat view should hydrate inherited turns from SQLite"
    );

    assert!(
        forked_view.read_with(visual_cx, |pane, _| {
            !pane.items().is_empty() && pane.items().iter().all(|item| item.turn() <= 1)
        }),
        "forked chat view must only hydrate turns 1..=1"
    );

    assert!(
        forked_view.read_with(visual_cx, |pane, _| {
            matches!(
                pane.rows().first().map(AsRef::as_ref),
                Some(PreparedRow::ForkBanner(_))
            ) && matches!(
                pane.rows().last().map(AsRef::as_ref),
                Some(PreparedRow::ForkBoundary(_))
            )
        }),
        "forked chat must show fork context banner at top and boundary divider after inherited turn 1"
    );

    assert!(visual_cx.debug_bounds("fork-context-banner").is_some());
    assert!(visual_cx.debug_bounds("fork-open-parent-btn").is_some());
    assert!(visual_cx.debug_bounds("fork-boundary-divider").is_some());

    // Submit a prompt in the forked chat and verify handoff context reaches the provider.
    captured.lock().clear();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Try Option B instead", window, cx);
        composer.submit_current(window, cx);
    });

    wait_until(visual_cx, 120, 15, |_visual_cx| !captured.lock().is_empty()).await;

    let submissions = captured.lock().clone();

    assert_eq!(submissions.len(), 1);
    assert!(submissions[0].text.starts_with(FORK_HANDOFF_OPEN_TAG));
    assert!(
        submissions[0]
            .text
            .contains("First turn architecture question")
    );
    assert!(
        !submissions[0]
            .text
            .contains("Second turn deep dive excluded")
    );
    assert!(submissions[0].text.ends_with("Try Option B instead"));

    // Wait for the follow-up turn to settle and verify ForkBoundary remains between turn 1 and turn 2.
    for _ in 0..120 {
        visual_cx.run_until_parked();

        let footer_count = forked_view.read_with(visual_cx, |pane, _| {
            pane.rows()
                .iter()
                .filter(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                .count()
        });

        if footer_count >= 2 {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    visual_cx.run_until_parked();

    forked_view.read_with(visual_cx, |pane, _| {
        let rows = pane.rows();

        let footer_1_idx = rows
            .iter()
            .position(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(f) if f.turn == 1))
            .expect("inherited turn 1 footer");

        let boundary_idx = rows
            .iter()
            .position(|row| matches!(row.as_ref(), PreparedRow::ForkBoundary(_)))
            .expect("fork boundary divider");

        let user_2_idx = rows
            .iter()
            .position(|row| matches!(row.as_ref(), PreparedRow::UserMessage(u) if u.turn == 2))
            .expect("new turn 2 user message");

        assert_eq!(boundary_idx, footer_1_idx + 1);
        assert_eq!(user_2_idx, boundary_idx + 1);
    });

    // Clicking Open parent navigates back to the parent chat.
    click_debug(visual_cx, "fork-open-parent-btn");

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(source_chat.chat_id.clone())
    );

    // Return to the forked chat and delete the parent chat: banner stays visible without Open parent.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&forked_chat_id, cx);
    });

    visual_cx.run_until_parked();

    store.update(visual_cx, |store, cx| {
        store
            .delete_chat(&source_chat.chat_id, cx)
            .expect("delete parent chat");
    });

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("fork-context-banner").is_some());
    assert!(visual_cx.debug_bounds("fork-open-parent-btn").is_none());
}

#[gpui::test]
async fn rewind_turn_ui_gates_by_capability_selects_scope_truncates_and_prefills_composer(
    cx: &mut TestAppContext,
) {
    use nmd_chat::agent_client::{RewindChatOutcome, RewindChatRequest};
    use nmd_protocol::chat::RewindScope;
    use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
    use tokio::time::sleep;

    struct MockRewindClient {
        events_tx: UnboundedSender<ClientEvent>,
        rewinds: Arc<Mutex<Vec<RewindChatRequest>>>,
        supports_rewind: bool,
    }

    impl TestAgentClient for MockRewindClient {
        fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
            let supports_rewind = self.supports_rewind;

            Box::pin(async move {
                Ok(InitializeOutcome {
                    agent_name: Some("MockRewind".to_string()),
                    agent_version: Some("1.0".to_string()),
                    capabilities: ClientCapabilities {
                        supports_images: true,
                        supports_rewind_conversation: supports_rewind,
                        supports_rewind_files: supports_rewind,
                        ..ClientCapabilities::default()
                    },
                })
            })
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let tx = self.events_tx.clone();

            Box::pin(async move {
                let _ = tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("ok: {}", submission.text),
                });

                sleep(Duration::from_millis(15)).await;

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn rewind_chat(
            &self,
            request: RewindChatRequest,
        ) -> BoxFuture<'_, Result<RewindChatOutcome, ChatError>> {
            self.rewinds.lock().push(request);

            Box::pin(async { Ok(RewindChatOutcome::default()) })
        }
    }

    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    let rewinds = Arc::new(Mutex::new(Vec::new()));
    let rewinds_for_factory = Arc::clone(&rewinds);

    let factory = fn_client_factory(move |request| {
        let (events_tx, rx) = unbounded_channel();

        let client: SharedAgentClient = Arc::new(MockRewindClient {
            events_tx,
            rewinds: Arc::clone(&rewinds_for_factory),
            supports_rewind: request.provider.ty() == ProviderType::Claude,
        });

        Ok((client, rx))
    });

    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("in-memory bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let workspace = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            project_dir.path().to_string_lossy().to_string(),
            Some("Rewind WS".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let providers = store.read_with(visual_cx, |s, _| s.providers().to_vec());

    let claude_provider = providers
        .iter()
        .find(|p| p.ty() == ProviderType::Claude)
        .cloned()
        .expect("builtin claude provider");

    let acp_provider = providers
        .iter()
        .find(|p| p.ty() == ProviderType::Antigravity)
        .cloned()
        .expect("builtin antigravity provider");

    let acp_chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(workspace.id.clone()),
            Some(acp_provider.id.clone()),
            Some("ACP No Rewind".to_string()),
            cx,
        )
        .expect("create acp chat")
    });

    visual_cx.run_until_parked();

    let (acp_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);

        (
            ws_view.active_chat_view().expect("acp active chat view"),
            ws_view.composer_view().clone(),
        )
    });

    // 1. Run 1 turn on ACP/Antigravity chat and verify Rewind button stays hidden on hover.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("No native rewind here", window, cx);
        composer.submit_current(window, cx);
    });

    for _ in 0..120 {
        visual_cx.run_until_parked();

        let footers = acp_view.read_with(visual_cx, |pane, _| {
            pane.rows()
                .iter()
                .filter(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                .count()
        });

        if footers >= 1 {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    let acp_user_key = acp_view.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::UserMessage(u) if u.turn == 1 => Some(u.key.clone()),
                _ => None,
            })
            .expect("acp turn 1 user row")
    });

    acp_view.update(visual_cx, |pane, cx| {
        pane.set_message_row_hover(
            acp_user_key.clone(),
            MessageActionTarget::User(acp_user_key.clone()),
            true,
            cx,
        );
    });

    for _ in 0..20 {
        visual_cx.run_until_parked();

        visual_cx
            .background_executor
            .timer(Duration::from_millis(16))
            .await;
    }

    assert!(
        visual_cx.debug_bounds("user-rewind:turn-1").is_none(),
        "ACP chat must hide Rewind button"
    );

    let _ = acp_chat;

    // 2. Create Claude chat, run 2 real turns, hover Turn 2 user bubble, pick scope, and rewind.
    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(workspace.id.clone()),
            Some(claude_provider.id.clone()),
            Some("Rewind UI Chat".to_string()),
            cx,
        )
        .expect("create claude chat")
    });

    visual_cx.run_until_parked();

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("claude active chat view")
    });

    for (expected_footers, prompt) in [
        (1usize, "First prompt stays"),
        (2usize, "Second prompt to edit"),
    ] {
        composer.update_in(visual_cx, |composer, window, cx| {
            composer.set_draft_text(prompt, window, cx);
            composer.submit_current(window, cx);
        });

        for _ in 0..120 {
            visual_cx.run_until_parked();

            let footers = chat_view.read_with(visual_cx, |pane, _| {
                pane.rows()
                    .iter()
                    .filter(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                    .count()
            });

            if footers >= expected_footers {
                break;
            }

            visual_cx
                .background_executor
                .timer(Duration::from_millis(15))
                .await;
        }
    }

    let turn_2_user_key = chat_view.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::UserMessage(u) if u.turn == 2 => Some(u.key.clone()),
                _ => None,
            })
            .expect("claude turn 2 user row")
    });

    chat_view.update(visual_cx, |pane, cx| {
        pane.set_message_row_hover(
            turn_2_user_key.clone(),
            MessageActionTarget::User(turn_2_user_key.clone()),
            true,
            cx,
        );
    });

    wait_until(visual_cx, 40, 16, |visual_cx| {
        visual_cx.debug_bounds("user-rewind:turn-2").is_some()
    })
    .await;

    click_debug(visual_cx, "user-rewind:turn-2");

    click_debug(visual_cx, "rewind-scope:conversation");

    click_debug_no_park(visual_cx, "confirm-ok:confirm-rewind-turn");

    for _ in 0..120 {
        visual_cx.run_until_parked();

        if !rewinds.lock().is_empty()
            && chat_view.read_with(visual_cx, |pane, _| {
                !pane.items().is_empty() && pane.items().iter().all(|item| item.turn() < 2)
            })
        {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(16))
            .await;
    }

    let _ = chat;
    let captured_rewinds = rewinds.lock().clone();

    assert_eq!(captured_rewinds.len(), 1);
    assert_eq!(captured_rewinds[0].target_turn, 2);
    assert_eq!(captured_rewinds[0].scope, RewindScope::ConversationOnly);

    assert!(
        chat_view.read_with(visual_cx, |pane, _| {
            !pane.items().is_empty() && pane.items().iter().all(|item| item.turn() < 2)
        }),
        "chat view must truncate turn 2 items after rewind"
    );

    let composer_text = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .composer_view()
            .read(cx)
            .draft_text(cx)
    });

    assert_eq!(
        composer_text, "Second prompt to edit",
        "rewound prompt must be restored to composer"
    );
}

#[gpui::test]
async fn queued_prompts_full_controls_edit_reorder_pause_overflow_and_steer(
    cx: &mut TestAppContext,
) {
    use nmd_protocol::chat::{QueuePauseReason, SteeringMode, TranscriptItem, TurnOutcome};
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::sync::oneshot;

    struct BlockingQueueClient {
        events_tx: UnboundedSender<ClientEvent>,
        cancel_signal: Arc<Mutex<Option<oneshot::Sender<()>>>>,
        sent_prompts: Arc<Mutex<Vec<String>>>,
    }

    impl TestAgentClient for BlockingQueueClient {
        fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
            Box::pin(async {
                Ok(InitializeOutcome {
                    agent_name: Some("BlockingQueue".to_string()),
                    agent_version: Some("1.0".to_string()),
                    capabilities: ClientCapabilities {
                        supports_images: true,
                        steering_mode: Some(SteeringMode::CancelRestart),
                        ..ClientCapabilities::default()
                    },
                })
            })
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let tx = self.events_tx.clone();
            let cancel_signal = Arc::clone(&self.cancel_signal);
            let sent_prompts = Arc::clone(&self.sent_prompts);

            Box::pin(async move {
                sent_prompts.lock().push(submission.text.clone());

                if submission.text == "hold_turn" {
                    let (cancel_tx, cancel_rx) = oneshot::channel();

                    *cancel_signal.lock() = Some(cancel_tx);

                    let _ = tx.send(ClientEvent::AssistantTextDelta {
                        delta: "holding...".to_string(),
                    });

                    let _ = cancel_rx.await;

                    return Ok(PromptOutcome {
                        stop_reason: PromptStopReason::Cancelled,
                        usage: None,
                    });
                }

                let _ = tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("done:{}", submission.text),
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn cancel_turn(
            &self,
            _external_chat_id: ExternalChatId,
        ) -> BoxFuture<'_, Result<(), ChatError>> {
            let cancel_signal = Arc::clone(&self.cancel_signal);

            Box::pin(async move {
                if let Some(tx) = cancel_signal.lock().take() {
                    let _ = tx.send(());
                }

                Ok(())
            })
        }
    }

    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    let sent_prompts = Arc::new(Mutex::new(Vec::new()));
    let sent_prompts_for_factory = Arc::clone(&sent_prompts);

    let factory = simple_client_factory(move |events_tx| BlockingQueueClient {
        events_tx,
        cancel_signal: Arc::new(Mutex::new(None)),
        sent_prompts: Arc::clone(&sent_prompts_for_factory),
    });

    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("in-memory bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let workspace = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            project_dir.path().to_string_lossy().to_string(),
            Some("Queue UI WS".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let provider_id = store.read_with(visual_cx, |s, _| {
        s.default_provider().expect("default provider").id.clone()
    });

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(workspace.id.clone()),
            Some(provider_id),
            Some("Queue UI Chat".to_string()),
            cx,
        )
        .expect("create chat")
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat view")
    });

    // 1. Start a blocking turn so subsequent submissions enqueue.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("hold_turn", window, cx);
        composer.submit_current(window, cx);
    });

    for _ in 0..120 {
        visual_cx.run_until_parked();

        if chat_view.read_with(visual_cx, |pane, _| {
            pane.slots().phase == ChatPhase::Prompting
        }) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert_eq!(
        chat_view.read_with(visual_cx, |pane, _| pane.slots().phase),
        ChatPhase::Prompting
    );

    // 2. Queue 5 prompts sequentially so concurrent Tokio tasks cannot reorder enqueue order.
    for (idx, text) in ["q1", "q2", "q3", "q4", "q5"].into_iter().enumerate() {
        let expected_len = idx + 1;

        composer.update_in(visual_cx, |composer, window, cx| {
            composer.set_draft_text(text, window, cx);
            composer.submit_current(window, cx);
        });

        for _ in 0..80 {
            visual_cx.run_until_parked();

            if chat_view.read_with(visual_cx, |pane, _| {
                pane.slots().queued_prompts.as_ref().map(Vec::len) == Some(expected_len)
            }) {
                break;
            }

            visual_cx
                .background_executor
                .timer(Duration::from_millis(15))
                .await;
        }
    }

    wait_until(visual_cx, 40, 15, |visual_cx| {
        visual_cx.debug_bounds("queued-show-more").is_some()
    })
    .await;

    let queued_texts: Vec<String> = chat_view.read_with(visual_cx, |pane, _| {
        pane.slots()
            .queued_prompts
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|item| item.text.clone())
            .collect()
    });

    assert_eq!(queued_texts, vec!["q1", "q2", "q3", "q4", "q5"]);

    assert!(visual_cx.debug_bounds("queued-row:3").is_some());
    assert!(
        visual_cx.debug_bounds("queued-row:4").is_none(),
        "5th queued row must stay collapsed until expanded"
    );

    click_debug(visual_cx, "queued-show-more");

    assert!(
        visual_cx.debug_bounds("queued-row:4").is_some(),
        "5th queued row must appear after expanding"
    );

    // 3. Manual Pause -> verify QueuePauseReason::Manual and Resume button appears.
    click_debug_no_park(visual_cx, "queued-pause");

    for _ in 0..40 {
        visual_cx.run_until_parked();

        if visual_cx.debug_bounds("queued-resume").is_some()
            && chat_view.read_with(visual_cx, |pane, _| {
                pane.slots().queue_paused_reason == Some(QueuePauseReason::Manual)
            })
        {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert_eq!(
        chat_view.read_with(visual_cx, |pane, _| pane.slots().queue_paused_reason),
        Some(QueuePauseReason::Manual)
    );

    // 4. Move item #2 ("q2") up to index 0.
    click_debug_no_park(visual_cx, "queued-up:1");

    for _ in 0..40 {
        visual_cx.run_until_parked();

        let first_text = chat_view.read_with(visual_cx, |pane, _| {
            pane.slots()
                .queued_prompts
                .as_ref()
                .and_then(|q| q.first())
                .map(|i| i.text.clone())
        });

        if first_text.as_deref() == Some("q2") {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert_eq!(
        chat_view.read_with(visual_cx, |pane, _| {
            pane.slots()
                .queued_prompts
                .as_ref()
                .and_then(|q| q.first())
                .map(|i| i.text.clone())
        }),
        Some("q2".to_string())
    );

    // 5. Type an unsent draft, edit queued row 0 ("q2"), save, and verify stashed draft restored.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("unsent draft", window, cx);
    });

    visual_cx.run_until_parked();

    click_debug_no_park(visual_cx, "queued-edit:0");

    for _ in 0..40 {
        visual_cx.run_until_parked();

        if visual_cx.debug_bounds("queued-editing-banner").is_some()
            && chat_view.read_with(visual_cx, |pane, _| {
                pane.slots()
                    .queued_prompts
                    .as_ref()
                    .and_then(|q| q.first())
                    .and_then(|i| i.editing)
                    == Some(true)
            })
        {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "q2"
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("q2 updated", window, cx);
    });

    visual_cx.run_until_parked();

    click_debug_no_park(visual_cx, "queued-editing-save");

    for _ in 0..40 {
        visual_cx.run_until_parked();

        let first = chat_view.read_with(visual_cx, |pane, _| {
            pane.slots()
                .queued_prompts
                .as_ref()
                .and_then(|q| q.first())
                .cloned()
        });

        if first
            .as_ref()
            .is_some_and(|i| i.text == "q2 updated" && i.editing == Some(false))
        {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(visual_cx.debug_bounds("queued-editing-banner").is_none());
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "unsent draft",
        "saving a queued edit must restore the stashed composer draft"
    );

    // 6. Edit row 1 ("q1") then cancel -> stashed draft restored and item unlocked.
    click_debug(visual_cx, "queued-edit:1");

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "q1"
    );

    click_debug_no_park(visual_cx, "queued-editing-cancel");

    for _ in 0..40 {
        visual_cx.run_until_parked();

        if visual_cx.debug_bounds("queued-editing-banner").is_none()
            && chat_view.read_with(visual_cx, |pane, _| {
                pane.slots()
                    .queued_prompts
                    .as_ref()
                    .and_then(|q| q.get(1))
                    .and_then(|i| i.editing)
                    == Some(false)
            })
        {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "unsent draft"
    );

    // 7. Steer row 0 ("q2 updated") while Turn 1 is blocking (queue stays manually paused for rest).
    click_debug_no_park(visual_cx, "queued-steer:0");

    for _ in 0..120 {
        visual_cx.run_until_parked();

        let done_turns = chat_view.read_with(visual_cx, |pane, _| {
            pane.items()
                .iter()
                .filter(|item| matches!(item, TranscriptItem::TurnStatus(_)))
                .count()
        });

        if done_turns >= 2
            && chat_view.read_with(visual_cx, |pane, _| pane.slots().phase == ChatPhase::Ready)
        {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    let captured = sent_prompts.lock().clone();

    assert_eq!(captured, vec!["hold_turn", "q2 updated"]);

    let turn1_cancelled = chat_view.read_with(visual_cx, |pane, _| {
        pane.items().iter().any(|item| {
            matches!(
                item,
                TranscriptItem::TurnStatus(status)
                    if status.turn == 1 && status.status == TurnOutcome::Cancelled
            )
        })
    });

    assert!(turn1_cancelled, "steered turn must cancel Turn 1 cleanly");

    // 4 remaining items stay manually paused; clicking Clear removes them all.
    assert_eq!(
        chat_view.read_with(visual_cx, |pane, _| {
            pane.slots().queued_prompts.as_ref().map(Vec::len)
        }),
        Some(4)
    );

    click_debug_no_park(visual_cx, "queued-clear");

    for _ in 0..40 {
        visual_cx.run_until_parked();

        if chat_view.read_with(visual_cx, |pane, _| {
            pane.slots().queued_prompts.as_ref().map(Vec::len) == Some(0)
        }) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    let _ = chat;

    assert_eq!(
        chat_view.read_with(visual_cx, |pane, _| {
            pane.slots().queued_prompts.as_ref().map(Vec::len)
        }),
        Some(0)
    );
    assert_eq!(
        chat_view.read_with(visual_cx, |pane, _| pane.slots().queue_paused_reason),
        None
    );
}

#[gpui::test]
async fn topbar_more_menu_markdown_copy_and_file_export(cx: &mut TestAppContext) {
    struct SimpleEchoClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
    }

    impl TestAgentClient for SimpleEchoClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let tx = self.events_tx.clone();

            Box::pin(async move {
                let _ = tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("Here is the architecture for: {}", submission.text),
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let ws1_dir = TempDir::new().expect("ws1 dir");
    let factory = simple_client_factory(|events_tx| SimpleEchoClient { events_tx });

    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("in-memory bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws1 = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            ws1_dir.path().to_string_lossy().to_string(),
            Some("Alpha Project".to_string()),
            cx,
        )
        .expect("add ws1")
    });

    let provider_id = store.read_with(visual_cx, |s, _| {
        s.default_provider().expect("default provider").id.clone()
    });

    let _chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(ws1.id.clone()),
            Some(provider_id),
            Some("Export Architecture".to_string()),
            cx,
        )
        .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws = v.workspace_view().read(cx);

        (
            ws.active_chat_view().expect("active chat view"),
            ws.composer_view().clone(),
        )
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Explain architecture", window, cx);
        composer.submit_current(window, cx);
    });

    for _ in 0..120 {
        visual_cx.run_until_parked();

        let footers = chat_view.read_with(visual_cx, |pane, _| {
            pane.rows()
                .iter()
                .filter(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                .count()
        });

        if footers >= 1 {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    // 1. Open Topbar More Menu -> Copy as Markdown -> verify clipboard content.
    click_debug_no_park(visual_cx, "topbar-more-menu-trigger");

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("topbar-rename-chat").is_some());

    click_debug(visual_cx, "topbar-copy-md");

    wait_until(visual_cx, 40, 15, |vcx| {
        vcx.read_from_clipboard()
            .and_then(|item| item.text())
            .is_some()
    })
    .await;

    let clipboard_text = visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("copied markdown in clipboard");

    assert!(clipboard_text.contains("# Export Architecture"));
    assert!(clipboard_text.contains("- **Workspace:** Alpha Project"));
    assert!(clipboard_text.contains("## User\n\nExplain architecture"));
    assert!(
        clipboard_text
            .contains("## Assistant\n\nHere is the architecture for: Explain architecture")
    );

    // 2. Reopen Topbar More Menu -> Export as Markdown -> simulate Save dialog -> verify file.
    // Let the Copy toast auto-dismiss so the top-right ToastViewport does not occlude the menu.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(4_500));

    visual_cx.run_until_parked();

    click_debug(visual_cx, "topbar-more-menu-trigger");

    click_debug(visual_cx, "topbar-export-md");

    let prompted = wait_until(visual_cx, 40, 15, |vcx| vcx.did_prompt_for_new_path()).await;

    assert!(
        prompted,
        "export action must invoke native save path prompt"
    );

    let exported_path = ws1_dir.path().join("exported-chat.md");
    let target_for_prompt = exported_path.clone();

    visual_cx.simulate_new_path_selection(move |_dir| Some(target_for_prompt));

    wait_until(visual_cx, 40, 15, |_visual_cx| exported_path.is_file()).await;

    let written = fs::read_to_string(&exported_path).expect("read exported markdown file");

    assert!(written.contains("# Export Architecture"));
    assert!(written.contains("Here is the architecture for: Explain architecture"));
}

#[test]
fn auth_required_guidance_and_composer_height_cover_all_providers() {
    let claude = ProviderConfig {
        id: ProviderId::from("claude"),
        name: "Claude Code".to_string(),
        icon: "claudecode".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Claude(ClaudeProviderOptions {
            binary_path: String::new(),
            config_dir: String::new(),
            allow_bypass_permissions: true,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 0,
    };

    let claude_guidance = resolve_auth_guidance(Some(&claude), Some(ProviderType::Claude));

    assert_eq!(claude_guidance.provider_name, "Claude Code");
    assert_eq!(
        claude_guidance.login_command.as_deref(),
        Some("claude auth login")
    );
    assert_eq!(claude_guidance.env_var_hint, Some("ANTHROPIC_API_KEY"));

    let mut custom_claude = claude.clone();

    custom_claude.options = ProviderOptions::Claude(ClaudeProviderOptions {
        binary_path: "/Applications/Claude CLI/claude".to_string(),
        config_dir: String::new(),
        allow_bypass_permissions: true,
        extra_args: Vec::new(),
        debug_log: false,
        custom_api: None,
    });

    let custom_guidance = resolve_auth_guidance(Some(&custom_claude), Some(ProviderType::Claude));

    assert_eq!(
        custom_guidance.login_command.as_deref(),
        Some("\"/Applications/Claude CLI/claude\" auth login")
    );

    let codex = ProviderConfig {
        id: ProviderId::from("codex"),
        name: "Codex".to_string(),
        icon: "codex".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Codex(CodexProviderOptions {
            binary_path: String::new(),
            home_path: String::new(),
            allow_bypass_permissions: true,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 1,
    };

    let codex_guidance = resolve_auth_guidance(Some(&codex), Some(ProviderType::Codex));

    assert_eq!(codex_guidance.login_command.as_deref(), Some("codex login"));
    assert_eq!(codex_guidance.env_var_hint, Some("OPENAI_API_KEY"));

    let dsh = ProviderConfig {
        id: ProviderId::from("dsh"),
        name: "DeepSeek".to_string(),
        icon: "deepseek".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Dsh(DshProviderOptions {
            binary_path: String::new(),
            home_path: String::new(),
            allow_bypass_permissions: true,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 2,
    };

    let dsh_guidance = resolve_auth_guidance(Some(&dsh), Some(ProviderType::Dsh));

    assert_eq!(dsh_guidance.login_command, None);
    assert_eq!(dsh_guidance.env_var_hint, Some("DEEPSEEK_API_KEY"));

    let antigravity = ProviderConfig {
        id: ProviderId::from("antigravity"),
        name: "Antigravity".to_string(),
        icon: "antigravity".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Antigravity(AntigravityProviderOptions {
            binary_path: String::new(),
            allow_bypass_permissions: true,
            auto_allow_mcp_in_auto_mode: false,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 3,
    };

    let agy_guidance = resolve_auth_guidance(Some(&antigravity), Some(ProviderType::Antigravity));

    assert_eq!(agy_guidance.provider_name, "Antigravity");
    assert_eq!(agy_guidance.login_command, None);
    assert_eq!(agy_guidance.env_var_hint, None);
    assert_eq!(
        agy_guidance.custom_hint_i18n_key,
        Some("auth_required.hint_antigravity")
    );

    let acp = ProviderConfig {
        id: ProviderId::from("gemini-acp"),
        name: "Gemini CLI".to_string(),
        icon: "geminicli".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: false,
        options: ProviderOptions::Acp(AcpProviderOptions {
            preset: Some("gemini-cli".to_string()),
            command: "gemini".to_string(),
            args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 4,
    };

    let acp_guidance = resolve_auth_guidance(Some(&acp), Some(ProviderType::Acp));

    assert_eq!(acp_guidance.provider_name, "Gemini CLI");
    assert_eq!(acp_guidance.login_command, None);
    assert_eq!(acp_guidance.env_var_hint, None);

    let error_session = ComposerSessionState {
        provider_id: Some(claude.id.clone()),
        provider_type: Some(ProviderType::Claude),
        phase: ChatPhase::Error,
        last_error: Some("401 unauthorized".to_string()),
        ..ComposerSessionState::default()
    };

    let auth_session = ComposerSessionState {
        phase: ChatPhase::AuthRequired,
        ..error_session.clone()
    };

    let empty_expanded = HashSet::new();

    let error_height = compute_composer_height_with_prompt_state(
        px(56.0),
        &error_session,
        false,
        None,
        Some(&claude),
        0.0,
        0,
        0,
        false,
        &empty_expanded,
        false,
        false,
    );

    let auth_claude_height = compute_composer_height_with_prompt_state(
        px(56.0),
        &auth_session,
        false,
        None,
        Some(&claude),
        0.0,
        0,
        0,
        false,
        &empty_expanded,
        false,
        false,
    );

    let auth_acp_height = compute_composer_height_with_prompt_state(
        px(56.0),
        &auth_session,
        false,
        None,
        Some(&acp),
        0.0,
        0,
        0,
        false,
        &empty_expanded,
        false,
        false,
    );

    assert!(
        auth_claude_height > error_height,
        "auth recovery card must reserve more vertical space than the 1-line error strip"
    );
    assert!(
        auth_claude_height > auth_acp_height,
        "providers with a CLI login command row must reserve space for the command snippet"
    );
}

#[gpui::test]
async fn auth_required_card_copy_command_settings_deep_link_and_reconnect(cx: &mut TestAppContext) {
    struct AuthRecoveryClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        fail_prompt: Arc<AtomicBool>,
    }

    impl TestAgentClient for AuthRecoveryClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let events_tx = self.events_tx.clone();
            let should_fail = self.fail_prompt.load(Ordering::SeqCst);

            Box::pin(async move {
                if should_fail {
                    let message = "401 unauthorized: please run claude auth login";

                    // Simulate a CLI emitting the error text as an assistant delta right before
                    // returning the turn error so we verify deduplication into a single Notice.
                    let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                        delta: message.to_string(),
                    });

                    return Err(ChatError::auth_required(message));
                }

                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("Authenticated reply: {}", submission.text),
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let ws_dir = TempDir::new().expect("ws dir");
    let spawn_count = Arc::new(AtomicUsize::new(0));
    let fail_prompt = Arc::new(AtomicBool::new(true));
    let spawn_count_for_factory = Arc::clone(&spawn_count);
    let fail_prompt_for_factory = Arc::clone(&fail_prompt);

    let factory = simple_client_factory(move |events_tx| {
        spawn_count_for_factory.fetch_add(1, Ordering::SeqCst);

        AuthRecoveryClient {
            events_tx,
            fail_prompt: Arc::clone(&fail_prompt_for_factory),
        }
    });

    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("in-memory bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            ws_dir.path().to_string_lossy().to_string(),
            Some("Auth Lab".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let claude_id = ProviderId::from("claude");

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(ws.id.clone()),
            Some(claude_id.clone()),
            Some("Claude Auth".to_string()),
            cx,
        )
        .expect("create claude chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);

        (
            ws_view.active_chat_view().expect("active chat view"),
            ws_view.composer_view().clone(),
        )
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Say hello", window, cx);
        composer.submit_current(window, cx);
    });

    wait_until(visual_cx, 120, 15, |visual_cx| {
        visual_cx.debug_bounds("auth-required-card").is_some()
    })
    .await;

    assert!(
        visual_cx.debug_bounds("auth-required-card").is_some(),
        "AuthRequired card must render above the composer"
    );
    assert!(
        visual_cx
            .debug_bounds("auth-required-error-detail")
            .is_some(),
        "AuthRequired card must display the error detail once inside the card"
    );
    assert!(
        visual_cx
            .debug_bounds("composer-last-error-banner")
            .is_none(),
        "duplicate generic red error bar must stay hidden while AuthRequired card is visible"
    );

    let (assistant_count, notices) = chat_view.read_with(visual_cx, |pane, _| {
        let assistant_count = pane
            .rows()
            .iter()
            .filter(|row| matches!(row.as_ref(), PreparedRow::AssistantMarkdown(_)))
            .count();

        let notices: Vec<String> = pane
            .rows()
            .iter()
            .filter_map(|row| match row.as_ref() {
                PreparedRow::Notice(notice) => Some(notice.message.to_string()),
                _ => None,
            })
            .collect();

        (assistant_count, notices)
    });

    assert_eq!(
        assistant_count, 0,
        "duplicate black assistant text matching the auth error must be removed"
    );
    assert!(
        notices.is_empty(),
        "AuthRequired error must not emit a duplicate red notice row above the auth card"
    );

    let phase = store.read_with(visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|entry| entry.chat_id == chat.chat_id)
            .map(|entry| entry.phase)
    });

    assert_eq!(phase, Some(ChatPhase::AuthRequired));

    // 1. Copy login command -> clipboard holds `claude auth login`.
    click_debug(visual_cx, "auth-copy-command-btn");

    let copied = visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("copied login command");

    assert_eq!(copied, "claude auth login");

    // 2. Open Provider Settings -> Settings opens on Providers with Claude selected.
    click_debug(visual_cx, "auth-open-settings-btn");

    let (settings_open, is_providers_tab, selected_provider) =
        view.read_with(visual_cx, |v, cx| {
            let dialog = v.settings_dialog().read(cx);

            (
                v.overlays().read(cx).is_settings_open(),
                dialog.is_providers_section_for_test(),
                dialog
                    .providers_panel_for_test()
                    .read(cx)
                    .selected_provider_id_for_test(),
            )
        });

    assert!(settings_open, "Settings dialog must open");
    assert!(
        is_providers_tab,
        "Settings dialog must navigate straight to the Providers tab"
    );
    assert_eq!(selected_provider, Some(claude_id));

    // Close settings, resolve credentials, then click Reconnect.
    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());

    overlays.update(visual_cx, |ov, cx| ov.dismiss_dialogs(cx));

    visual_cx
        .background_executor
        .timer(Duration::from_millis(250))
        .await;

    visual_cx.run_until_parked();

    fail_prompt.store(false, Ordering::SeqCst);

    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

    click_debug_no_park(visual_cx, "auth-reconnect-btn");

    for _ in 0..120 {
        visual_cx.run_until_parked();

        let current_phase = store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|entry| entry.chat_id == chat.chat_id)
                .map(|entry| entry.phase)
        });

        if current_phase == Some(ChatPhase::Ready)
            && visual_cx.debug_bounds("auth-required-card").is_none()
        {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert_eq!(
        spawn_count.load(Ordering::SeqCst),
        2,
        "Reconnect must spawn a fresh client process so updated credentials take effect"
    );
    assert!(
        visual_cx.debug_bounds("auth-required-card").is_none(),
        "AuthRequired card must disappear after successful reconnect"
    );

    let recovered_phase = store.read_with(visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|entry| entry.chat_id == chat.chat_id)
            .map(|entry| entry.phase)
    });

    assert_eq!(recovered_phase, Some(ChatPhase::Ready));
}

#[gpui::test]
async fn auth_required_during_startup_resume_shows_card_and_retries_prompt(
    cx: &mut TestAppContext,
) {
    struct StartupAuthClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        fail_initialize: Arc<AtomicBool>,
    }

    impl TestAgentClient for StartupAuthClient {
        fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
            let should_fail = self.fail_initialize.load(Ordering::SeqCst);

            Box::pin(async move {
                if should_fail {
                    return Err(ChatError::auth_required(
                        "Missing OPENAI_API_KEY; run codex login",
                    ));
                }

                Ok(InitializeOutcome {
                    capabilities: ClientCapabilities::default(),
                    agent_name: Some("Codex Test".to_string()),
                    agent_version: Some("1.0".to_string()),
                })
            })
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let events_tx = self.events_tx.clone();

            Box::pin(async move {
                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("Recovered answer: {}", submission.text),
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let ws_dir = TempDir::new().expect("ws dir");
    let spawn_count = Arc::new(AtomicUsize::new(0));
    let fail_initialize = Arc::new(AtomicBool::new(true));
    let spawn_count_for_factory = Arc::clone(&spawn_count);
    let fail_initialize_for_factory = Arc::clone(&fail_initialize);

    let factory = simple_client_factory(move |events_tx| {
        spawn_count_for_factory.fetch_add(1, Ordering::SeqCst);

        StartupAuthClient {
            events_tx,
            fail_initialize: Arc::clone(&fail_initialize_for_factory),
        }
    });

    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("in-memory bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            ws_dir.path().to_string_lossy().to_string(),
            Some("Codex Lab".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(ws.id.clone()),
            Some(ProviderId::from("codex")),
            Some("Codex Startup Auth".to_string()),
            cx,
        )
        .expect("create codex chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);

        (
            ws_view.active_chat_view().expect("active chat view"),
            ws_view.composer_view().clone(),
        )
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Check auth recovery", window, cx);
        composer.submit_current(window, cx);
    });

    wait_until(visual_cx, 120, 15, |visual_cx| {
        visual_cx.debug_bounds("auth-required-card").is_some()
    })
    .await;

    assert!(
        visual_cx.debug_bounds("auth-required-card").is_some(),
        "startup AuthRequired failure must show the AuthRequired recovery card"
    );
    assert!(
        visual_cx
            .debug_bounds("auth-required-error-detail")
            .is_some(),
        "startup AuthRequired failure has no transcript notice, so the card shows the detail once"
    );

    let toasts_empty = view.read_with(visual_cx, |v, cx| {
        v.overlays().read(cx).toasts.read(cx).is_empty()
    });

    assert!(
        toasts_empty,
        "AuthRequired card must not also pop a bottom-right toast"
    );

    let phase = store.read_with(visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|entry| entry.chat_id == chat.chat_id)
            .map(|entry| entry.phase)
    });

    assert_eq!(
        phase,
        Some(ChatPhase::AuthRequired),
        "startup AuthRequired error must stay AuthRequired instead of degrading to Error"
    );

    // Fix credentials and click Reconnect & Retry.
    fail_initialize.store(false, Ordering::SeqCst);

    click_debug_no_park(visual_cx, "auth-reconnect-btn");

    for _ in 0..120 {
        visual_cx.run_until_parked();

        let footers = chat_view.read_with(visual_cx, |pane, _| {
            pane.rows()
                .iter()
                .filter(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                .count()
        });

        if footers >= 1 {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        spawn_count.load(Ordering::SeqCst) >= 2,
        "Reconnect & Retry must spawn a fresh authenticated client"
    );
    assert!(
        visual_cx.debug_bounds("auth-required-card").is_none(),
        "AuthRequired card must disappear after successful retry"
    );

    let assistant_reply = chat_view.read_with(visual_cx, |pane, _| {
        pane.rows().iter().find_map(|row| match row.as_ref() {
            PreparedRow::AssistantMarkdown(assistant) => {
                assistant.preview_text.as_ref().map(ToString::to_string)
            }
            _ => None,
        })
    });

    assert_eq!(
        assistant_reply.as_deref(),
        Some("Recovered answer: Check auth recovery")
    );
}

#[gpui::test]
async fn window_visibility_throttles_streaming_and_flushes_on_restore(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("visibility-repo");

    fs::create_dir_all(&workspace_dir).expect("create workspace dir");

    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(workspace_dir.display().to_string(), None, cx)
            .expect("add workspace");

        store
            .create_chat(None, None, Some("Visibility throttle".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat view")
    });

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat.chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("u-1"),
                        turn: 1,
                        text: "Stream slowly".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1_700_000_000_000,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("a-1"),
                        turn: 1,
                        text: "Initial".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: true,
                        created_at_ms: 1_700_000_000_100,
                    })),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Prompting,
                    title: "Visibility throttle".to_string(),
                    active_turn_started_at_ms: Some(1_700_000_000_000),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(store.read_with(visual_cx, |s, _| s.is_window_visible()));
    assert_eq!(bridge.desired_stream_coalesce_ms(), 16);
    assert!(chat_view.read_with(visual_cx, |pane, _| pane.is_window_visible()));
    assert!(chat_view.read_with(visual_cx, |pane, _| pane.is_elapsed_ticker_active()));

    // Hide the window (minimized, Cmd+H, or occluded).
    visual_cx.simulate_visibility_change(WindowVisibility::Hidden);
    visual_cx.run_until_parked();

    assert!(!store.read_with(visual_cx, |s, _| s.is_window_visible()));
    assert_eq!(
        bridge.desired_stream_coalesce_ms(),
        HIDDEN_PUBLISHER_COALESCE_MS
    );
    assert!(!chat_view.read_with(visual_cx, |pane, _| pane.is_window_visible()));
    assert!(!chat_view.read_with(visual_cx, |pane, _| pane.is_elapsed_ticker_active()));

    let (reconciles_before, renders_before) = chat_view.read_with(visual_cx, |pane, _| {
        (pane.reconcile_count(), pane.render_count())
    });

    for rev in 2..=6 {
        chat_view.update(visual_cx, |pane, cx| {
            pane.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat.chat_id.clone(),
                    from_revision: rev - 1,
                    to_revision: rev,
                    ops: vec![ViewOp::AppendText {
                        item_id: TranscriptItemId::from("a-1"),
                        delta: format!(" chunk-{rev}"),
                    }],
                }],
                cx,
            );
        });

        visual_cx.run_until_parked();
    }

    let (reconciles_hidden, renders_hidden, has_deferred, hidden_item_text) =
        chat_view.read_with(visual_cx, |pane, _| {
            let text = pane.items().iter().find_map(|item| match item {
                TranscriptItem::AssistantMessage(msg) => Some(msg.text.clone()),
                _ => None,
            });

            (
                pane.reconcile_count(),
                pane.render_count(),
                pane.has_deferred_updates(),
                text,
            )
        });

    assert_eq!(
        reconciles_hidden, reconciles_before,
        "hidden streaming patches must skip transcript row reconciliation"
    );
    assert_eq!(
        renders_hidden, renders_before,
        "hidden streaming patches must not trigger ChatView redraws"
    );
    assert!(has_deferred);
    assert_eq!(
        hidden_item_text.as_deref(),
        Some("Initial chunk-2 chunk-3 chunk-4 chunk-5 chunk-6")
    );

    // Restore visibility and confirm a single flush reconciles all buffered text.
    visual_cx.simulate_visibility_change(WindowVisibility::Visible);
    visual_cx.run_until_parked();

    assert!(store.read_with(visual_cx, |s, _| s.is_window_visible()));
    assert_eq!(bridge.desired_stream_coalesce_ms(), 16);
    assert!(chat_view.read_with(visual_cx, |pane, _| pane.is_window_visible()));
    assert!(chat_view.read_with(visual_cx, |pane, _| pane.is_elapsed_ticker_active()));

    let (reconciles_after, has_deferred_after, rendered_text) =
        chat_view.read_with(visual_cx, |pane, _| {
            let text = pane.rows().iter().find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(assistant) => {
                    assistant.preview_text.as_ref().map(ToString::to_string)
                }
                _ => None,
            });

            (pane.reconcile_count(), pane.has_deferred_updates(), text)
        });

    assert_eq!(
        reconciles_after,
        reconciles_before + 1,
        "restoring visibility must flush buffered streaming patches in one reconcile"
    );
    assert!(!has_deferred_after);
    assert_eq!(
        rendered_text.as_deref(),
        Some("Initial chunk-2 chunk-3 chunk-4 chunk-5 chunk-6")
    );
}

#[gpui::test]
async fn frame_rate_limit_setting_and_display_refresh_update_coalescing(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("fps-repo");

    fs::create_dir_all(&workspace_dir).expect("create workspace dir");

    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (store, overlays, settings_dialog) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.state().clone(),
            main_view.overlays().clone(),
            main_view.settings_dialog().clone(),
        )
    });

    let chat = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(workspace_dir.display().to_string(), None, cx)
            .expect("add workspace");

        store
            .create_chat(None, None, Some("Frame pacing".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    // Default VSync tracks the initial 60Hz TestDisplay refresh interval (16ms).
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.frame_rate_limit()),
        FrameRateLimit::Vsync
    );
    assert_eq!(bridge.desired_stream_coalesce_ms(), 16);

    // Moving to a 144Hz display under VSync lowers backend coalescing to 6ms.
    visual_cx.simulate_display_refresh_interval_change(
        DisplayId::new(1),
        Some(Duration::from_secs(1) / 144),
    );

    visual_cx.run_until_parked();

    assert_eq!(bridge.desired_stream_coalesce_ms(), 6);

    // Open Settings -> General and verify the frame rate dropdown renders and toggles.
    overlays.update(visual_cx, |o, cx| {
        o.open_settings(cx);
    });

    visual_cx.run_until_parked();

    settings_dialog.update(visual_cx, |dialog, cx| {
        dialog.scroll_to_bottom_for_test(cx);
    });

    visual_cx.run_until_parked();

    click_debug(visual_cx, "settings-frame-rate-select");

    assert!(settings_dialog.read_with(visual_cx, |d, _| d.is_frame_rate_select_open_for_test()));

    // Escape closes the dropdown without dismissing the Settings modal.
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(!settings_dialog.read_with(visual_cx, |d, _| d.is_frame_rate_select_open_for_test()));
    assert!(overlays.read_with(visual_cx, |o, _| o.is_settings_open()));

    // Verify all explicit FPS options update backend coalescing and persist cleanly.
    let cases = [
        (FrameRateLimit::Fps144, 6),
        (FrameRateLimit::Fps120, 8),
        (FrameRateLimit::Fps60, 16),
        (FrameRateLimit::Fps30, 33),
        (FrameRateLimit::Vsync, 6),
    ];

    for (limit, expected_ms) in cases {
        store.update(visual_cx, |store, cx| {
            store.set_frame_rate_limit(limit, cx);
        });

        visual_cx.run_until_parked();

        assert_eq!(bridge.desired_stream_coalesce_ms(), expected_ms);

        let hydrated = bridge
            .rehydrate_state_for_test()
            .await
            .expect("rehydrate saved preferences");

        assert_eq!(
            hydrated.persisted_app_state.preferences.frame_rate_limit,
            limit
        );
    }

    // Verify 30 fps pacing coalesces back-to-back streaming patches until the 33ms interval elapses.
    store.update(visual_cx, |store, cx| {
        store.set_frame_rate_limit(FrameRateLimit::Fps30, cx);
    });

    overlays.update(visual_cx, |o, cx| {
        o.dismiss_dialogs(cx);
    });

    visual_cx.run_until_parked();

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat view")
    });

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat.chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 1,
                    total_items: 1,
                },
                items: vec![TranscriptItem::AssistantMessage(Box::new(
                    AssistantMessageItem {
                        id: TranscriptItemId::from("a-fps"),
                        turn: 1,
                        text: "Start".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: true,
                        created_at_ms: 1_700_000_000_000,
                    },
                ))],
                slots: ViewSlots {
                    phase: ChatPhase::Prompting,
                    title: "Frame pacing".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let reconciles_before = chat_view.read_with(visual_cx, |pane, _| pane.reconcile_count());

    for rev in 2..=4 {
        chat_view.update(visual_cx, |pane, cx| {
            pane.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat.chat_id.clone(),
                    from_revision: rev - 1,
                    to_revision: rev,
                    ops: vec![ViewOp::AppendText {
                        item_id: TranscriptItemId::from("a-fps"),
                        delta: format!(" p{rev}"),
                    }],
                }],
                cx,
            );
        });
    }

    visual_cx.run_until_parked();

    assert_eq!(
        chat_view.read_with(visual_cx, |pane, _| pane.reconcile_count()),
        reconciles_before + 1,
        "first patch flushes immediately while rapid follow-up patches wait for the 30fps budget"
    );
    assert!(chat_view.read_with(visual_cx, |pane, _| pane.has_deferred_updates()));

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(35));

    visual_cx.run_until_parked();

    assert_eq!(
        chat_view.read_with(visual_cx, |pane, _| pane.reconcile_count()),
        reconciles_before + 2
    );
    assert!(!chat_view.read_with(visual_cx, |pane, _| pane.has_deferred_updates()));

    let final_text = chat_view.read_with(visual_cx, |pane, _| {
        pane.rows().iter().find_map(|row| match row.as_ref() {
            PreparedRow::AssistantMarkdown(assistant) => {
                assistant.preview_text.as_ref().map(ToString::to_string)
            }
            _ => None,
        })
    });

    assert_eq!(final_text.as_deref(), Some("Start p2 p3 p4"));
}

#[gpui::test]
async fn settings_appearance_custom_themes_typography_and_status_bar_roundtrip(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (store, overlays, settings_dialog) = view.read_with(visual_cx, |v, _| {
        (
            v.state().clone(),
            v.overlays().clone(),
            v.settings_dialog().clone(),
        )
    });

    overlays.update(visual_cx, |o, cx| o.open_settings(cx));

    settings_dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Appearance, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("settings-light-theme-select")
            .is_some(),
        "Appearance section should render independent light theme selector"
    );
    assert!(
        visual_cx
            .debug_bounds("settings-dark-theme-select")
            .is_some(),
        "Appearance section should render independent dark theme selector"
    );
    assert!(
        visual_cx
            .debug_bounds("settings-code-theme-select")
            .is_some(),
        "Appearance section should render code syntax theme selector"
    );
    assert!(
        visual_cx.debug_bounds("settings-accent-select").is_some(),
        "Appearance section should render color-dot accent dropdown"
    );
    assert!(
        visual_cx
            .debug_bounds("settings-diff-palette-select")
            .is_some(),
        "Appearance section should render diff palette selector"
    );
    assert!(
        visual_cx
            .debug_bounds("settings-font-family-select")
            .is_some(),
        "Appearance section should render searchable font family selector"
    );

    let dec_bounds_before = visual_cx
        .debug_bounds("settings-font-size-dec")
        .expect("Appearance section should render font size decrement button");

    let input_bounds_before = visual_cx
        .debug_bounds("settings-font-size-input")
        .expect("Appearance section should render manual font size input");

    let inc_bounds_before = visual_cx
        .debug_bounds("settings-font-size-inc")
        .expect("Appearance section should render font size increment button");

    assert!(
        visual_cx.debug_bounds("settings-font-size-reset").is_none(),
        "Reset button should be hidden at default font size"
    );

    // Verify manual font size typing, live apply, clamping on Enter, arrow stepping, and invalid revert.
    let font_size_input = settings_dialog.read_with(visual_cx, |dialog, cx| {
        dialog
            .appearance_panel_for_test()
            .read(cx)
            .font_size_input_for_test()
            .clone()
    });

    font_size_input.update_in(visual_cx, |input, window, cx| {
        input.clear(window, cx);

        let handle = input.focus_handle(cx);

        window.focus(&handle, cx);
    });

    visual_cx.simulate_input("20.5");
    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        assert!((cx.theme().typography.body_font_size - 20.5).abs() < 0.01);
    });

    let reset_bounds = visual_cx
        .debug_bounds("settings-font-size-reset")
        .expect("Reset button should appear when font size differs from default");

    let dec_bounds_after = visual_cx
        .debug_bounds("settings-font-size-dec")
        .expect("Font size decrement button should remain rendered");

    let input_bounds_after = visual_cx
        .debug_bounds("settings-font-size-input")
        .expect("Font size input should remain rendered");

    let inc_bounds_after = visual_cx
        .debug_bounds("settings-font-size-inc")
        .expect("Font size increment button should remain rendered");

    assert!(
        reset_bounds.right() < dec_bounds_after.left(),
        "Reset button should appear to the left of the minus button (reset={reset_bounds:?}, dec={dec_bounds_after:?})"
    );
    assert!(
        (inc_bounds_after.origin.x - inc_bounds_before.origin.x).abs() < px(0.5)
            && (input_bounds_after.origin.x - input_bounds_before.origin.x).abs() < px(0.5)
            && (dec_bounds_after.origin.x - dec_bounds_before.origin.x).abs() < px(0.5),
        "Showing the reset button should not shift the stepper controls horizontally"
    );

    // Out-of-range value clamps to CHAT_FONT_SIZE_MAX (24) on Enter.
    font_size_input.update_in(visual_cx, |input, window, cx| {
        input.clear(window, cx);
    });

    visual_cx.simulate_input("99");
    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        assert!((cx.theme().typography.body_font_size - 24.0).abs() < 0.01);
    });

    assert_eq!(
        font_size_input.read_with(visual_cx, |input, _| input.text().to_string()),
        "24"
    );

    // Arrow down steps font size by 0.5 while input is focused.
    visual_cx.simulate_keystrokes("down");
    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        assert!((cx.theme().typography.body_font_size - 23.5).abs() < 0.01);
    });

    assert_eq!(
        font_size_input.read_with(visual_cx, |input, _| input.text().to_string()),
        "23.5"
    );

    // Non-half decimal snaps to nearest 0.5 on Enter (14.3 -> 14.5).
    font_size_input.update_in(visual_cx, |input, window, cx| {
        input.clear(window, cx);
    });

    visual_cx.simulate_input("14.3");
    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();

    assert_eq!(
        font_size_input.read_with(visual_cx, |input, _| input.text().to_string()),
        "14.5"
    );

    // Invalid input reverts to last committed value on Enter; Escape does not close Settings.
    font_size_input.update_in(visual_cx, |input, window, cx| {
        input.clear(window, cx);
    });

    visual_cx.simulate_input("abc");
    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();

    assert_eq!(
        font_size_input.read_with(visual_cx, |input, _| input.text().to_string()),
        "14.5"
    );

    font_size_input.update_in(visual_cx, |input, window, cx| {
        input.clear(window, cx);
    });

    visual_cx.simulate_input("5");
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert_eq!(
        font_size_input.read_with(visual_cx, |input, _| input.text().to_string()),
        "14.5"
    );
    assert!(
        overlays.read_with(visual_cx, |o, _| o.is_settings_open()),
        "Escape from font size input should revert draft without dismissing Settings"
    );

    // Verify independent Chat transcript font size defaults to 14px, supports manual input + arrow stepping, and renders reset on the left.
    let transcript_font_size_input = settings_dialog.read_with(visual_cx, |dialog, cx| {
        dialog
            .appearance_panel_for_test()
            .read(cx)
            .transcript_font_size_input_for_test()
            .clone()
    });

    assert_eq!(
        transcript_font_size_input.read_with(visual_cx, |input, _| input.text().to_string()),
        "14"
    );

    assert!(
        visual_cx
            .debug_bounds("settings-transcript-font-size-reset")
            .is_none(),
        "Transcript font size reset button should be hidden at default 14px"
    );

    transcript_font_size_input.update_in(visual_cx, |input, window, cx| {
        input.clear(window, cx);

        let handle = input.focus_handle(cx);

        window.focus(&handle, cx);
    });

    visual_cx.simulate_input("16.5");
    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        assert!((cx.theme().typography.compact_font_size - 16.5).abs() < 0.01);
    });

    let transcript_reset_bounds = visual_cx
        .debug_bounds("settings-transcript-font-size-reset")
        .expect("Transcript reset button should appear when size differs from default");

    let transcript_dec_bounds = visual_cx
        .debug_bounds("settings-transcript-font-size-dec")
        .expect("Transcript decrement button should remain rendered");

    assert!(
        transcript_reset_bounds.right() < transcript_dec_bounds.left(),
        "Transcript reset button should appear to the left of the minus button"
    );

    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        assert!((cx.theme().typography.compact_font_size - 17.0).abs() < 0.01);
    });

    assert_eq!(
        transcript_font_size_input.read_with(visual_cx, |input, _| input.text().to_string()),
        "17"
    );

    // Seed system fonts and verify FontSelect search, Enter commit, and Escape dismissal without closing Settings.
    visual_cx.update(|_window, cx| {
        set_system_font_catalog(
            vec![
                ".AppleSystemUIFont".to_string(),
                "Segoe UI Variable Text".to_string(),
                "Inter".to_string(),
                "Cascadia Mono".to_string(),
                "JetBrains Mono".to_string(),
                "PingFang SC".to_string(),
                "Georgia".to_string(),
                "Menlo".to_string(),
            ],
            cx,
        );
    });

    let (ui_font_select, mono_font_select, font_select) =
        settings_dialog.read_with(visual_cx, |dialog, cx| {
            let panel = dialog.appearance_panel_for_test().read(cx);

            (
                panel.ui_font_select_for_test().clone(),
                panel.mono_font_select_for_test().clone(),
                panel.font_select_for_test().clone(),
            )
        });

    // Pick a custom UI font and monospace font through the new FontSelect controls.
    ui_font_select.update_in(visual_cx, |picker, window, cx| {
        picker.open(window, cx);
        picker.set_search_query_for_test("inter", cx);
    });

    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        assert_eq!(cx.theme().ui_font_family.as_ref(), "Inter");
    });

    mono_font_select.update_in(visual_cx, |picker, window, cx| {
        picker.open(window, cx);
        picker.set_search_query_for_test("cascadia", cx);
    });

    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        assert_eq!(cx.theme().mono_font_family.as_ref(), "Cascadia Mono");
    });

    font_select.update_in(visual_cx, |picker, window, cx| {
        picker.open(window, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        font_select.read_with(visual_cx, |picker, _| picker.is_open()),
        "Font selector should open without blocking"
    );

    // Pressing Escape closes the font popover while keeping the Settings modal open.
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(
        !font_select.read_with(visual_cx, |picker, _| picker.is_open()),
        "Escape should close the open font selector"
    );
    assert!(
        overlays.read_with(visual_cx, |o, _| o.is_settings_open()),
        "Escape from font selector should not dismiss the Settings modal"
    );

    // Reopen, search for JetBrains Mono, and commit with Enter.
    font_select.update_in(visual_cx, |picker, window, cx| {
        picker.open(window, cx);
        picker.set_search_query_for_test("jet", cx);
    });

    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        assert_eq!(
            cx.theme().prose_font_family.as_deref(),
            Some("JetBrains Mono")
        );
    });

    let custom_json = r##"{
        "version": 1,
        "id": "amber-lab",
        "name": "Amber Lab",
        "variants": {
            "light": {
                "colors": {
                    "bgApp": "#FAF6F0",
                    "bgSidebar": "#F2ECE1",
                    "bgPanel": "#FFFFFF",
                    "fgPrimary": "#1E1915",
                    "accent": "#C26D1F"
                }
            },
            "dark": {
                "colors": {
                    "bgApp": "#181411",
                    "bgSidebar": "#110E0C",
                    "bgPanel": "#211C18",
                    "fgPrimary": "#F5EFE6",
                    "accent": "#E69545"
                }
            }
        }
    }"##;

    let imported = store.update(visual_cx, |store, cx| {
        store
            .import_custom_theme(custom_json, cx)
            .expect("import custom theme")
    });

    assert_eq!(imported.id, ThemeId::from("amber-lab"));

    store.update(visual_cx, |store, cx| {
        store.set_theme_preference(ThemePreference::Light, cx);
        store.set_light_theme_id(ThemeId::from("amber-lab"), cx);
        store.set_dark_theme_id(ThemeId::from("ocean"), cx);
        store.set_ui_font_family(Some("Inter"), cx);
        store.set_mono_font_family(Some("Cascadia Mono"), cx);
        store.set_font_antialiasing(FontAntialiasing::Off, cx);
        store.set_chat_font_size(18.5, cx);
        store.set_transcript_font_size(15.5, cx);
        store.set_chat_font_family(Some("Georgia"), cx);
        store.set_code_theme("dracula", cx);
        store.set_diff_palette(DiffPalettePreference::ColorblindSafe, cx);
        store.set_chat_width(ChatWidthPreference::Wide, cx);
    });

    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        let theme = cx.theme();

        assert_eq!(theme.id.as_ref(), "amber-lab");
        assert!((theme.typography.body_font_size - 18.5).abs() < 0.01);
        assert!((theme.typography.compact_font_size - 15.5).abs() < 0.01);
        assert_eq!(theme.ui_font_family.as_ref(), "Inter");
        assert_eq!(theme.mono_font_family.as_ref(), "Cascadia Mono");
        assert_eq!(theme.prose_font_family.as_deref(), Some("Georgia"));
        assert_eq!(theme.code_theme.as_deref(), Some("dracula"));
        assert_eq!(cx.text_rendering_mode(), TextRenderingMode::Aliased);
    });

    store.update(visual_cx, |store, cx| {
        store.set_font_antialiasing(FontAntialiasing::Grayscale, cx);
    });

    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        assert_eq!(cx.text_rendering_mode(), TextRenderingMode::Grayscale);
    });

    // Switch to Dark mode and verify independent dark theme ("ocean") activates.
    store.update(visual_cx, |store, cx| {
        store.set_theme_preference(ThemePreference::Dark, cx);
    });

    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        assert_eq!(cx.theme().id.as_ref(), "ocean");
    });

    // Deleting the selected light custom theme falls back to "default".
    store.update(visual_cx, |store, cx| {
        let deleted = store
            .delete_custom_theme(&ThemeId::from("amber-lab"), cx)
            .expect("delete custom theme");

        assert!(deleted);
    });

    visual_cx.run_until_parked();

    let rehydrated = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate state");

    assert_eq!(
        rehydrated.persisted_app_state.preferences.light_theme_id,
        ThemeId::from("default")
    );
    assert_eq!(
        rehydrated.persisted_app_state.preferences.dark_theme_id,
        ThemeId::from("ocean")
    );
    assert_eq!(rehydrated.persisted_app_state.preferences.font_size, 18.5);
    assert_eq!(
        rehydrated
            .persisted_app_state
            .preferences
            .ui_font_family
            .as_deref(),
        Some("Inter")
    );
    assert_eq!(
        rehydrated
            .persisted_app_state
            .preferences
            .mono_font_family
            .as_deref(),
        Some("Cascadia Mono")
    );
    assert_eq!(
        rehydrated.persisted_app_state.preferences.font_antialiasing,
        FontAntialiasing::Grayscale
    );
    assert_eq!(
        rehydrated
            .persisted_app_state
            .preferences
            .chat_font_family
            .as_deref(),
        Some("Georgia")
    );
    assert_eq!(
        rehydrated.persisted_app_state.preferences.code_theme,
        "dracula"
    );
    assert_eq!(
        rehydrated.persisted_app_state.preferences.diff_palette,
        DiffPalettePreference::ColorblindSafe
    );
    assert_eq!(
        rehydrated.persisted_app_state.preferences.chat_width,
        ChatWidthPreference::Wide
    );

    // Reorder and reset status bar items.
    store.update(visual_cx, |store, cx| {
        store.set_status_bar_items(
            vec![
                StatusBarItemConfig {
                    id: StatusBarItemId::TokensPerSec,
                    visible: true,
                },
                StatusBarItemConfig {
                    id: StatusBarItemId::GitBranch,
                    visible: false,
                },
                StatusBarItemConfig {
                    id: StatusBarItemId::Ttft,
                    visible: true,
                },
                StatusBarItemConfig {
                    id: StatusBarItemId::CacheHitRate,
                    visible: true,
                },
            ],
            cx,
        );
    });

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.preferences().status_bar_items[0].id),
        StatusBarItemId::TokensPerSec
    );

    store.update(visual_cx, |store, cx| {
        store.set_status_bar_items(DEFAULT_STATUS_BAR_ITEMS.to_vec(), cx);
    });

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.preferences().status_bar_items[0].id),
        StatusBarItemId::GitBranch
    );
}

#[gpui::test]
async fn settings_status_bar_dual_lane_drag_drop_reorder_and_quick_toggle(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (store, overlays, settings_dialog, status_bar) = view.read_with(visual_cx, |v, cx| {
        (
            v.state().clone(),
            v.overlays().clone(),
            v.settings_dialog().clone(),
            v.workspace_view().read(cx).status_bar().clone(),
        )
    });

    overlays.update(visual_cx, |o, cx| o.open_settings(cx));

    settings_dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Appearance, cx);
    });

    visual_cx.run_until_parked();

    settings_dialog.update(visual_cx, |d, cx| {
        d.scroll_to_bottom_for_test(cx);
    });

    visual_cx.run_until_parked();

    let available_lane = visual_cx
        .debug_bounds("status-bar-lane:available")
        .expect("available status bar lane");

    let active_lane = visual_cx
        .debug_bounds("status-bar-lane:active")
        .expect("active status bar lane");

    assert!(
        available_lane.size.height >= px(48.0),
        "empty available lane must keep drop target height"
    );
    assert!(
        active_lane.size.height >= px(48.0),
        "active lane must have valid drop target height"
    );
    assert!(
        available_lane.center().y < active_lane.center().y,
        "available lane must render above active lane"
    );

    let simulate_drag = |visual_cx: &mut gpui::VisualTestContext,
                         from: gpui::Point<gpui::Pixels>,
                         to: gpui::Point<gpui::Pixels>| {
        visual_cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());

        visual_cx.simulate_mouse_move(
            point(from.x + px(10.0), from.y),
            Some(MouseButton::Left),
            Modifiers::none(),
        );

        visual_cx.simulate_mouse_move(to, Some(MouseButton::Left), Modifiers::none());
        visual_cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        visual_cx.run_until_parked();
    };

    let active_ids = |visual_cx: &mut gpui::VisualTestContext| -> Vec<StatusBarItemId> {
        store.read_with(visual_cx, |s, _| {
            s.preferences()
                .status_bar_items
                .iter()
                .filter(|item| item.visible)
                .map(|item| item.id)
                .collect()
        })
    };

    let available_ids = |visual_cx: &mut gpui::VisualTestContext| -> Vec<StatusBarItemId> {
        store.read_with(visual_cx, |s, _| {
            s.preferences()
                .status_bar_items
                .iter()
                .filter(|item| !item.visible)
                .map(|item| item.id)
                .collect()
        })
    };

    // 1. Drag TTFT from Active lane into empty Available lane to hide it.
    let ttft_chip = visual_cx
        .debug_bounds("status-bar-chip:ttft")
        .expect("ttft chip in active lane");

    assert!(
        active_lane.contains(&ttft_chip.center()),
        "ttft chip should start inside active lane"
    );

    simulate_drag(
        visual_cx,
        point(ttft_chip.origin.x + px(14.0), ttft_chip.center().y),
        available_lane.center(),
    );

    assert_eq!(available_ids(visual_cx), vec![StatusBarItemId::Ttft]);
    assert_eq!(
        active_ids(visual_cx),
        vec![
            StatusBarItemId::GitBranch,
            StatusBarItemId::CacheHitRate,
            StatusBarItemId::TokensPerSec,
        ]
    );

    let ttft_in_available = visual_cx
        .debug_bounds("status-bar-chip:ttft")
        .expect("ttft chip after moving to available lane");

    let available_lane_after = visual_cx
        .debug_bounds("status-bar-lane:available")
        .expect("available lane after drop");

    assert!(
        available_lane_after.contains(&ttft_in_available.center()),
        "ttft chip must now render inside the available lane"
    );

    // 2. Reorder within Active lane: drag TokensPerSec onto the left half of GitBranch.
    let tps_chip = visual_cx
        .debug_bounds("status-bar-chip:tokens-per-sec")
        .expect("tokens-per-sec chip");

    let git_chip = visual_cx
        .debug_bounds("status-bar-chip:git-branch")
        .expect("git-branch chip");

    simulate_drag(
        visual_cx,
        point(tps_chip.origin.x + px(14.0), tps_chip.center().y),
        point(git_chip.origin.x + px(6.0), git_chip.center().y),
    );

    assert_eq!(
        active_ids(visual_cx),
        vec![
            StatusBarItemId::TokensPerSec,
            StatusBarItemId::GitBranch,
            StatusBarItemId::CacheHitRate,
        ]
    );

    // 3. Reorder forward within Active lane: drag TokensPerSec onto the right half of CacheHitRate.
    let tps_chip = visual_cx
        .debug_bounds("status-bar-chip:tokens-per-sec")
        .expect("tokens-per-sec chip at index 0");

    let cache_chip = visual_cx
        .debug_bounds("status-bar-chip:cache-hit-rate")
        .expect("cache-hit-rate chip at index 2");

    simulate_drag(
        visual_cx,
        point(tps_chip.origin.x + px(14.0), tps_chip.center().y),
        point(cache_chip.right() - px(6.0), cache_chip.center().y),
    );

    assert_eq!(
        active_ids(visual_cx),
        vec![
            StatusBarItemId::GitBranch,
            StatusBarItemId::CacheHitRate,
            StatusBarItemId::TokensPerSec,
        ]
    );

    // 4. Drag TTFT from Available lane back into Active lane right before CacheHitRate.
    let ttft_chip = visual_cx
        .debug_bounds("status-bar-chip:ttft")
        .expect("ttft chip in available lane");

    let cache_chip = visual_cx
        .debug_bounds("status-bar-chip:cache-hit-rate")
        .expect("cache-hit-rate chip in active lane");

    simulate_drag(
        visual_cx,
        point(ttft_chip.origin.x + px(14.0), ttft_chip.center().y),
        point(cache_chip.origin.x + px(6.0), cache_chip.center().y),
    );

    assert!(available_ids(visual_cx).is_empty());
    assert_eq!(
        active_ids(visual_cx),
        vec![
            StatusBarItemId::GitBranch,
            StatusBarItemId::Ttft,
            StatusBarItemId::CacheHitRate,
            StatusBarItemId::TokensPerSec,
        ]
    );

    // Verify live StatusBar reflects the exact active order.
    let live_ids: Vec<StatusBarItemId> = status_bar
        .read_with(visual_cx, |bar, cx| bar.item_displays_for_test(cx))
        .into_iter()
        .map(|(id, _)| id)
        .collect();

    assert_eq!(live_ids, active_ids(visual_cx));

    // 5. Quick-click x removes GitBranch to Available, and clicking + appends it back to Active.
    click_debug(visual_cx, "status-bar-chip-action:git-branch");

    assert_eq!(available_ids(visual_cx), vec![StatusBarItemId::GitBranch]);
    assert_eq!(
        active_ids(visual_cx),
        vec![
            StatusBarItemId::Ttft,
            StatusBarItemId::CacheHitRate,
            StatusBarItemId::TokensPerSec,
        ]
    );

    click_debug(visual_cx, "status-bar-chip-action:git-branch");

    assert!(available_ids(visual_cx).is_empty());
    assert_eq!(
        active_ids(visual_cx),
        vec![
            StatusBarItemId::Ttft,
            StatusBarItemId::CacheHitRate,
            StatusBarItemId::TokensPerSec,
            StatusBarItemId::GitBranch,
        ]
    );
}

#[gpui::test]
async fn settings_workspaces_shortcuts_mcp_and_diagnostics_roundtrip(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("settings-ws");
    let extra_dir = temp_dir.path().join("extra-lib");

    fs::create_dir_all(&workspace_dir).expect("create workspace dir");
    fs::create_dir_all(&extra_dir).expect("create extra dir");

    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (store, overlays, settings_dialog) = view.read_with(visual_cx, |v, _| {
        (
            v.state().clone(),
            v.overlays().clone(),
            v.settings_dialog().clone(),
        )
    });

    // 1. Workspaces settings: rename, default provider/model/thought, extra dirs, trust policy.
    let mut ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(workspace_dir.display().to_string(), None, cx)
            .expect("add workspace")
    });

    let first_provider_id = store.read_with(visual_cx, |s, _| s.providers()[0].id.clone());

    ws.name = "Renamed Project".to_string();
    ws.default_provider_id = Some(first_provider_id.clone());
    ws.trust_policy = Some(WorkspaceTrustPolicy::AgentAsks);

    ws.additional_dirs = vec![
        extra_dir.display().to_string(),
        extra_dir.display().to_string(),
        workspace_dir.display().to_string(),
    ];

    let updated_ws = store.update(visual_cx, |store, cx| {
        store.update_workspace(ws.clone(), cx).expect("update ws")
    });

    assert_eq!(updated_ws.name, "Renamed Project");
    assert_eq!(
        updated_ws.additional_dirs,
        vec![extra_dir.display().to_string()]
    );
    assert_eq!(
        updated_ws.trust_policy,
        Some(WorkspaceTrustPolicy::AgentAsks)
    );

    let rehydrated_ws = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate ws")
        .workspaces
        .into_iter()
        .find(|entry| entry.id == ws.id)
        .expect("persisted workspace");

    assert_eq!(rehydrated_ws.name, "Renamed Project");
    assert_eq!(rehydrated_ws.default_provider_id, Some(first_provider_id));

    // Verify Workspaces renders as a full-bleed master-detail split layout and switches cleanly.
    overlays.update(visual_cx, |o, cx| o.open_settings(cx));

    settings_dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Workspaces, cx);
    });

    visual_cx.run_until_parked();

    let ws_rail_selector: &'static str =
        Box::leak(format!("workspace-rail-row:{}", ws.id.as_str()).into_boxed_str());

    assert!(
        visual_cx
            .debug_bounds("settings-workspaces-panel")
            .is_some(),
        "Workspaces section should render full-bleed split panel"
    );
    assert!(
        visual_cx.debug_bounds(ws_rail_selector).is_some(),
        "Workspaces master rail should list the workspace row"
    );
    assert!(
        visual_cx.debug_bounds("workspace-rail-global").is_some(),
        "Workspaces master rail should include Global defaults row"
    );
    assert!(
        visual_cx.debug_bounds("workspace-detail-title").is_some(),
        "Workspaces detail pane should render selected workspace header"
    );
    assert!(
        visual_cx.debug_bounds("settings-ws-provider").is_some(),
        "Workspaces detail pane should render workspace provider selector"
    );

    let workspaces_panel =
        settings_dialog.read_with(visual_cx, |d, _| d.workspaces_panel_for_test().clone());

    workspaces_panel.update(visual_cx, |panel, cx| {
        panel.select_global_defaults_for_test(cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("settings-ws-provider").is_none(),
        "Switching to Global defaults should replace workspace detail controls"
    );

    workspaces_panel.update(visual_cx, |panel, cx| {
        panel.select_workspace(ws.id.clone(), cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("settings-ws-provider").is_some(),
        "Switching back to workspace rail row should restore workspace detail controls"
    );

    // 2. Shortcuts section: record a shortcut, detect conflicts, unbind, reset.

    settings_dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Shortcuts, cx);
    });

    visual_cx.run_until_parked();

    settings_dialog.update(visual_cx, |d, cx| {
        d.scroll_to_offset_y_for_test(px(260.0), cx);
    });

    visual_cx.run_until_parked();

    click_debug(visual_cx, "shortcut-record:nav.quickSearch");

    let shortcuts_panel =
        settings_dialog.read_with(visual_cx, |d, _| d.shortcuts_panel_for_test().clone());

    assert_eq!(
        shortcuts_panel.read_with(visual_cx, |p, _| p.recording_action_for_test()),
        Some(ACTION_NAV_QUICK_SEARCH)
    );

    visual_cx.simulate_keystrokes("cmd-shift-p");
    visual_cx.run_until_parked();

    assert_eq!(
        shortcuts_panel.read_with(visual_cx, |p, _| p.recording_action_for_test()),
        None
    );

    let recorded_spec = keystroke_to_shortcut_spec(
        &Keystroke::parse_with_os("cmd-shift-p", OperatingSystem::Mac).expect("keystroke"),
        OperatingSystem::Mac,
    );

    assert_eq!(recorded_spec.as_deref(), Some("secondary-shift-p"));

    visual_cx.update(|_window, cx| {
        let overrides = cx.global::<ActiveShortcuts>().overrides();

        assert!(overrides.contains_key(ACTION_NAV_QUICK_SEARCH));
    });

    // Verify conflict detection when two actions share the same binding.
    store.update(visual_cx, |store, cx| {
        store.set_keybinding(ACTION_NAV_QUICK_SEARCH, Some("secondary-n".to_string()), cx);
    });

    let overrides = store.read_with(visual_cx, |s, _| s.preferences().keybindings.clone());
    let conflicts = find_shortcut_conflicts(&overrides, OperatingSystem::Mac);

    assert!(conflicts.contains_key(ACTION_NAV_QUICK_SEARCH));
    assert!(conflicts.contains_key(ACTION_CHAT_NEW));

    store.update(visual_cx, |store, cx| {
        store.reset_all_keybindings(cx);
    });

    assert!(store.read_with(visual_cx, |s, _| s.preferences().keybindings.is_empty()));

    // 3. Agent -> MCP section: CRUD, JSON import (Skip vs Overwrite), Escape closes inline editor.
    settings_dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Mcp, cx);
    });

    visual_cx.run_until_parked();

    click_debug(visual_cx, "mcp-add-server");

    let mcp_panel = settings_dialog.read_with(visual_cx, |d, _| d.mcp_panel_for_test().clone());

    assert!(mcp_panel.read_with(visual_cx, |p, _| p.is_editor_open_for_test()));

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(!mcp_panel.read_with(visual_cx, |p, _| p.is_editor_open_for_test()));
    assert!(overlays.read_with(visual_cx, |o, _| o.is_settings_open()));

    let saved_stdio = store.update(visual_cx, |store, cx| {
        store
            .save_mcp_server(
                McpServerConfig {
                    id: McpServerId::from(String::new()),
                    name: "filesystem".to_string(),
                    scope: McpServerScope::Global,
                    workspace_id: None,
                    enabled: true,
                    updated_at_ms: now_ms(),
                    transport: McpTransportConfig::Stdio {
                        command: "npx".to_string(),
                        args: vec!["-y".to_string(), "mcp-fs".to_string()],
                        env: Vec::new(),
                        share_via_http: false,
                    },
                },
                cx,
            )
            .expect("save stdio mcp server")
    });

    assert_eq!(store.read_with(visual_cx, |s, _| s.mcp_servers().len()), 1);

    let import_json = r#"{
        "mcpServers": {
            "filesystem": { "command": "uvx", "args": ["mcp-fs-v2"] },
            "docs": { "url": "https://mcp.example.com/sse", "transport": "sse" }
        }
    }"#;

    let parsed_skip = parse_mcp_config_json(import_json, McpServerScope::Global, None, now_ms())
        .expect("parse mcp json");

    let skip_report = store
        .update(visual_cx, |store, cx| {
            store.import_mcp_servers(parsed_skip, McpImportConflictStrategy::Skip, cx)
        })
        .await
        .expect("import with skip");

    assert_eq!(skip_report.imported_count, 1);
    assert_eq!(skip_report.skipped_count, 1);
    assert_eq!(store.read_with(visual_cx, |s, _| s.mcp_servers().len()), 2);

    let parsed_overwrite =
        parse_mcp_config_json(import_json, McpServerScope::Global, None, now_ms())
            .expect("parse mcp json overwrite");

    let overwrite_report = store
        .update(visual_cx, |store, cx| {
            store.import_mcp_servers(parsed_overwrite, McpImportConflictStrategy::Overwrite, cx)
        })
        .await
        .expect("import with overwrite");

    assert_eq!(overwrite_report.updated_count, 2);

    store.update(visual_cx, |store, cx| {
        store
            .toggle_mcp_server_enabled(&saved_stdio.id, false, cx)
            .expect("toggle mcp disabled");
    });

    let hydrated_mcp = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate mcp")
        .mcp_servers;

    assert_eq!(hydrated_mcp.len(), 2);
    assert!(
        hydrated_mcp
            .iter()
            .any(|srv| srv.id == saved_stdio.id && !srv.enabled)
    );

    store.update(visual_cx, |store, cx| {
        let deleted = store
            .delete_mcp_server(&saved_stdio.id, cx)
            .expect("delete mcp");

        assert!(deleted);
    });

    assert_eq!(store.read_with(visual_cx, |s, _| s.mcp_servers().len()), 1);

    // 3b. Shared Stdio-to-HTTP, hosted external HTTP, and shared idle shutdown preference persistence.
    let saved_hosted = store.update(visual_cx, |store, cx| {
        store.set_mcp_shared_idle_shutdown(McpSharedIdleShutdown::TenMinutes, cx);

        store
            .save_mcp_server(
                McpServerConfig {
                    id: McpServerId::from(String::new()),
                    name: "ida-hosted".to_string(),
                    scope: McpServerScope::Global,
                    workspace_id: None,
                    enabled: true,
                    updated_at_ms: now_ms(),
                    transport: McpTransportConfig::Http {
                        url: "http://127.0.0.1:8737/mcp".to_string(),
                        headers: Vec::new(),
                        launch: Some(McpManagedLaunch {
                            command: "uvx".to_string(),
                            args: vec![
                                "ida-mcp".to_string(),
                                "http".to_string(),
                                "--host".to_string(),
                                "127.0.0.1".to_string(),
                                "--port".to_string(),
                                "8737".to_string(),
                            ],
                            env: Vec::new(),
                        }),
                    },
                },
                cx,
            )
            .expect("save hosted http mcp")
    });

    let rehydrated = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate hosted mcp and prefs");

    assert_eq!(
        rehydrated
            .persisted_app_state
            .preferences
            .mcp_shared_idle_shutdown,
        McpSharedIdleShutdown::TenMinutes
    );
    assert!(rehydrated.mcp_servers.iter().any(|srv| {
        srv.id == saved_hosted.id
            && matches!(
                &srv.transport,
                McpTransportConfig::Http {
                    url,
                    launch: Some(launch),
                    ..
                } if url == "http://127.0.0.1:8737/mcp" && launch.command == "uvx"
            )
    }));

    store.update(visual_cx, |store, cx| {
        let _ = store.delete_mcp_server(&saved_hosted.id, cx);
    });

    // 4. Diagnostics section: storage stats and orphan blob pruning.
    let _orphan = bridge
        .store_image_blob(b"orphan-image-bytes", "image/png")
        .expect("store orphan blob");

    settings_dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Diagnostics, cx);
    });

    visual_cx.run_until_parked();

    let bg = visual_cx.read(|cx| cx.background_executor().clone());

    let diag_before = bridge
        .storage_diagnostics_snapshot(&bg)
        .await
        .expect("diagnostics snapshot before prune");

    assert!(diag_before.blobs.count >= 1);
    assert!(diag_before.db.workspace_count >= 1);

    let prune_result = bridge
        .prune_orphan_blobs_on(&bg)
        .await
        .expect("prune orphan blobs");

    assert!(prune_result.pruned_count >= 1);

    let diag_after = bridge
        .storage_diagnostics_snapshot(&bg)
        .await
        .expect("diagnostics snapshot after prune");

    assert_eq!(diag_after.blobs.count, 0);
}

#[gpui::test]
async fn empty_chat_title_falls_back_to_localized_default_in_sidebar_and_topbar(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let ws_dir = TempDir::new().expect("workspace dir");
    let ws_path = ws_dir.path().to_string_lossy().to_string();

    {
        let now = now_ms();
        let ws_path_seed = ws_path.clone();

        let (db, ()) = Database::open_and_hydrate(temp_dir.path().join("nmd.sqlite"), move |db| {
            let ws = WorkspaceConfig {
                id: WorkspaceId::from("ws-legacy"),
                name: "LegacyRepo".to_string(),
                root_path: ws_path_seed.clone(),
                additional_dirs: Vec::new(),
                trust_policy: None,
                default_provider_id: None,
                workspace_type: WorkspaceType::Standard,
                bot_id: None,
                temporary: false,
                pinned: false,
                created_at_ms: now,
                updated_at_ms: now,
            };

            db.upsert_workspace(&ws, None)?;

            let untitled_chat = ChatRecord {
                chat_id: ChatId::from("chat-legacy-untitled"),
                workspace_id: ws.id.clone(),
                provider_id: None,
                provider_type: ProviderType::Antigravity,
                external_chat_id: ExternalChatId::from("ext-legacy-untitled"),
                cwd: ws_path_seed,
                title: String::new(),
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
                created_at_ms: now,
                updated_at_ms: now,
                last_activity_at_ms: None,
                archived_at_ms: None,
            };

            db.upsert_chat(&untitled_chat)
        })
        .expect("open sqlite");

        drop(db);
    }

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (en_empty, en_blank, en_trimmed) = visual_cx.update(|_window, cx| {
        (
            display_chat_title("", cx).to_string(),
            display_chat_title("   ", cx).to_string(),
            display_chat_title("  Release Fix  ", cx).to_string(),
        )
    });

    assert_eq!(en_empty, "New Chat");
    assert_eq!(en_blank, "New Chat");
    assert_eq!(en_trimmed, "Release Fix");

    let sidebar_title_bounds = visual_cx
        .debug_bounds("chat-row-title:chat-legacy-untitled")
        .expect("sidebar chat title bounds");

    assert!(
        sidebar_title_bounds.size.width > px(0.0) && sidebar_title_bounds.size.height > px(0.0),
        "untitled sidebar chat row must render fallback label instead of collapsing to zero height"
    );

    let topbar_title_bounds = visual_cx
        .debug_bounds("breadcrumb-chat-title")
        .expect("topbar breadcrumb chat title bounds");

    assert!(
        topbar_title_bounds.size.width > px(20.0) && topbar_title_bounds.size.height > px(0.0),
        "topbar breadcrumb must render fallback title for empty chat title"
    );

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let forked = store
        .update(visual_cx, |store, cx| {
            store.fork_chat(&ChatId::from("chat-legacy-untitled"), cx)
        })
        .await
        .expect("fork untitled chat");

    assert_eq!(forked.title, "New Chat (Fork)");

    store.update(visual_cx, |store, cx| {
        store.toggle_locale(cx);
    });

    visual_cx.run_until_parked();

    let zh_empty = visual_cx.update(|_window, cx| display_chat_title("", cx).to_string());

    assert_eq!(zh_empty, "新建对话");
}

#[cfg(target_os = "windows")]
#[gpui::test]
async fn windows_topbar_renders_flush_right_window_control_buttons(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (_view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge, window, cx)
    });

    visual_cx.run_until_parked();

    let viewport = visual_cx.update(|window, _cx| window.viewport_size());

    let strip = visual_cx
        .debug_bounds("topbar-window-controls")
        .expect("Windows caption strip bounds");

    let min_bounds = visual_cx
        .debug_bounds("window-control-minimize")
        .expect("Windows minimize button bounds");

    let max_bounds = visual_cx
        .debug_bounds("window-control-maximize")
        .expect("Windows maximize button bounds");

    let close_bounds = visual_cx
        .debug_bounds("window-control-close")
        .expect("Windows close button bounds");

    assert_eq!(min_bounds.size.width, px(WINDOWS_CAPTION_BUTTON_WIDTH));
    assert_eq!(max_bounds.size.width, px(WINDOWS_CAPTION_BUTTON_WIDTH));
    assert_eq!(close_bounds.size.width, px(WINDOWS_CAPTION_BUTTON_WIDTH));
    assert_eq!(strip.size.height, px(TITLEBAR_HEIGHT));
    assert_eq!(min_bounds.size.height, px(TITLEBAR_HEIGHT));
    assert_eq!(close_bounds.size.height, px(TITLEBAR_HEIGHT));
    assert!(min_bounds.origin.x < max_bounds.origin.x);
    assert!(max_bounds.origin.x < close_bounds.origin.x);
    assert!(
        (close_bounds.right() - viewport.width).abs() <= px(1.0),
        "close button should sit flush against the window right edge"
    );
    assert_eq!(close_bounds.origin.y, px(0.0));
}

#[gpui::test]
async fn topbar_breadcrumb_inline_rename_selects_old_title_and_cancels_on_outside_click(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, topbar) = view.read_with(visual_cx, |v, _| (v.state().clone(), v.topbar().clone()));

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/niumadev-repo".to_string(),
                Some("NiuMaDev".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(
                Some(ws.id),
                None,
                Some("Windows UI Display Issues".to_string()),
                cx,
            )
            .expect("create named chat")
    });

    visual_cx.run_until_parked();

    let title_bounds = visual_cx
        .debug_bounds("breadcrumb-chat-title")
        .expect("breadcrumb chat title bounds");

    let title_text_bounds = visual_cx
        .debug_bounds("breadcrumb-chat-title-text")
        .expect("breadcrumb chat title text bounds");

    visual_cx.simulate_event(MouseDownEvent {
        position: title_bounds.center(),
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    });

    visual_cx.simulate_event(MouseUpEvent {
        position: title_bounds.center(),
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 2,
    });

    visual_cx.run_until_parked();

    let rename_input = topbar.read_with(visual_cx, |bar, _| {
        assert!(bar.is_renaming(), "double-click should enter inline rename");

        bar.rename_input().clone()
    });

    assert!(visual_cx.debug_bounds("breadcrumb-chat-title").is_none());

    let rename_bounds = visual_cx
        .debug_bounds("breadcrumb-chat-rename")
        .expect("inline rename container bounds");

    let rename_text_bounds = visual_cx
        .debug_bounds("text-input-inline-slot")
        .expect("inline rename text slot bounds");

    assert_eq!(rename_bounds.size.height, px(26.0));
    assert_eq!(title_bounds.size.height, px(26.0));
    assert_eq!(
        rename_bounds.origin, title_bounds.origin,
        "inline rename chip origin must match display chip origin"
    );
    assert_eq!(
        rename_text_bounds.origin, title_text_bounds.origin,
        "entering inline rename must not shift title text horizontally or vertically"
    );
    assert_eq!(
        rename_text_bounds.size.height, title_text_bounds.size.height,
        "inline rename line height must match display title line height"
    );
    assert!(
        rename_bounds.size.width < px(260.0),
        "inline rename should hug the title instead of expanding to a wide pill, got {:?}",
        rename_bounds.size.width
    );

    rename_input.update_in(visual_cx, |input, window, cx| {
        assert_eq!(input.text(), "Windows UI Display Issues");
        assert_eq!(input.selected_text(), Some("Windows UI Display Issues"));
        assert!(input.focus_handle(cx).is_focused(window));

        input.replace_text_in_range(None, "Unsaved Draft Title", window, cx);

        assert_eq!(input.text(), "Unsaved Draft Title");
    });

    visual_cx.run_until_parked();

    // Clicking inside the rename input keeps editing active.
    let updated_rename_bounds = visual_cx
        .debug_bounds("breadcrumb-chat-rename")
        .expect("rename bounds after typing");

    visual_cx.simulate_click(updated_rename_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        topbar.read_with(visual_cx, |bar, _| bar.is_renaming()),
        "clicking inside the inline rename input must keep rename mode active"
    );

    // Clicking outside the rename input cancels editing and preserves the previous title.
    let outside_point = point(
        updated_rename_bounds.center().x,
        updated_rename_bounds.bottom() + px(120.0),
    );

    visual_cx.simulate_click(outside_point, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        !topbar.read_with(visual_cx, |bar, _| bar.is_renaming()),
        "clicking outside the inline rename input must cancel rename mode"
    );
    assert!(visual_cx.debug_bounds("breadcrumb-chat-rename").is_none());
    assert!(visual_cx.debug_bounds("breadcrumb-chat-title").is_some());
    assert_eq!(
        store.read_with(visual_cx, |s, _| {
            s.active_chat().map(|entry| entry.title.clone())
        }),
        Some("Windows UI Display Issues".to_string())
    );

    // Entering rename via the overflow menu also pre-fills and selects the existing title,
    // and pressing Enter commits the updated title.
    click_debug(visual_cx, "topbar-more-menu-trigger");

    click_debug(visual_cx, "topbar-rename-chat");

    assert!(topbar.read_with(visual_cx, |bar, _| bar.is_renaming()));

    rename_input.update_in(visual_cx, |input, window, cx| {
        assert_eq!(input.text(), "Windows UI Display Issues");
        assert_eq!(input.selected_text(), Some("Windows UI Display Issues"));

        input.replace_text_in_range(None, "Committed Breadcrumb Title", window, cx);
    });

    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();

    assert!(!topbar.read_with(visual_cx, |bar, _| bar.is_renaming()));
    assert_eq!(
        store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|entry| entry.chat_id == chat.chat_id)
                .map(|entry| entry.title.clone())
        }),
        Some("Committed Breadcrumb Title".to_string())
    );

    // Committing topbar inline rename must restore focus so workspace shortcuts keep working.
    let mod_prefix = visual_cx.update(|_w, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd"
        } else {
            "ctrl"
        }
    });

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    visual_cx.run_until_parked();

    let active_chat_after_commit = view
        .read_with(visual_cx, |v, cx| {
            v.workspace_view().read(cx).active_chat_view_for_test()
        })
        .expect("active chat view after commit rename");

    assert!(
        active_chat_after_commit.read_with(visual_cx, |p, _| p.is_find_open()),
        "FindInChat shortcut must still work immediately after committing topbar inline rename"
    );

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(!active_chat_after_commit.read_with(visual_cx, |p, _| p.is_find_open()));

    // Default-titled chats must also keep and select the displayed fallback title on rename.
    let ws_id = chat.workspace_id.clone();

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws_id), None, None, cx)
            .expect("create default-titled chat")
    });

    visual_cx.run_until_parked();

    let default_title_bounds = visual_cx
        .debug_bounds("breadcrumb-chat-title")
        .expect("default breadcrumb chat title bounds");

    visual_cx.simulate_event(MouseDownEvent {
        position: default_title_bounds.center(),
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    });

    visual_cx.simulate_event(MouseUpEvent {
        position: default_title_bounds.center(),
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 2,
    });

    visual_cx.run_until_parked();

    rename_input.read_with(visual_cx, |input, _| {
        assert_eq!(input.text(), "New Chat");
        assert_eq!(input.selected_text(), Some("New Chat"));
    });

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(!topbar.read_with(visual_cx, |bar, _| bar.is_renaming()));

    // Canceling topbar inline rename with Escape must also preserve workspace shortcut focus.
    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    visual_cx.run_until_parked();

    let active_chat_after_cancel = view
        .read_with(visual_cx, |v, cx| {
            v.workspace_view().read(cx).active_chat_view_for_test()
        })
        .expect("active chat view after cancel rename");

    assert!(
        active_chat_after_cancel.read_with(visual_cx, |p, _| p.is_find_open()),
        "FindInChat shortcut must still work immediately after canceling topbar inline rename"
    );

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();
}

#[gpui::test]
async fn sidebar_workspace_list_aligns_section_header_indentation_spacing_and_row_actions(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays, sidebar) = view.read_with(visual_cx, |v, _| {
        (v.state().clone(), v.overlays().clone(), v.sidebar().clone())
    });

    let (ws, chat_a, chat_b) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/niumadev-sidebar".to_string(),
                Some("NiuMaDev".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_a = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Sidebar Polish".to_string()),
                cx,
            )
            .expect("create chat a");

        let chat_b = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Active Session".to_string()),
                cx,
            )
            .expect("create chat b");

        (ws, chat_a, chat_b)
    });

    visual_cx.run_until_parked();

    // 1. Workspaces section header reveals the Add Workspace button on hover and collapses the list.
    let section_header = visual_cx
        .debug_bounds("sidebar-workspaces-header")
        .expect("workspaces section header bounds");

    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_none(),
        "add workspace button must stay hidden until hovering the Workspaces header"
    );

    visual_cx.simulate_mouse_move(section_header.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    click_debug(visual_cx, "sidebar-add-workspace");

    assert!(
        overlays.read_with(visual_cx, |o, _| o.is_add_workspace_open()),
        "clicking section header plus button must open Add Workspace dialog"
    );

    overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));
    visual_cx.run_until_parked();

    // 2. Indented chat titles align vertically with the workspace name and use 1px row spacing.
    let ws_header_sel: &'static str =
        Box::leak(format!("ws-header:{}", ws.id.as_str()).into_boxed_str());

    let ws_name_sel: &'static str =
        Box::leak(format!("ws-name:{}", ws.id.as_str()).into_boxed_str());

    let row_a_sel: &'static str =
        Box::leak(format!("chat-row:{}", chat_a.chat_id.as_str()).into_boxed_str());

    let row_b_sel: &'static str =
        Box::leak(format!("chat-row:{}", chat_b.chat_id.as_str()).into_boxed_str());

    let title_a_sel: &'static str =
        Box::leak(format!("chat-row-title:{}", chat_a.chat_id.as_str()).into_boxed_str());

    let ws_header_bounds = visual_cx
        .debug_bounds(ws_header_sel)
        .expect("workspace header bounds");

    let ws_name_bounds = visual_cx
        .debug_bounds(ws_name_sel)
        .expect("workspace name bounds");

    let row_a_bounds = visual_cx
        .debug_bounds(row_a_sel)
        .expect("chat a row bounds");

    let row_b_bounds = visual_cx
        .debug_bounds(row_b_sel)
        .expect("chat b row bounds");

    let title_a_bounds = visual_cx
        .debug_bounds(title_a_sel)
        .expect("chat a title bounds");

    assert_eq!(ws_header_bounds.size.height, px(32.0));
    assert_eq!(row_a_bounds.size.height, px(32.0));
    assert_eq!(
        row_a_bounds.origin.x,
        ws_header_bounds.origin.x + px(20.0),
        "chat row pill must be inset on the left to hug the indented title"
    );
    assert_eq!(
        row_a_bounds.right(),
        ws_header_bounds.right(),
        "chat row pill right edge must stay aligned with workspace header"
    );
    assert_eq!(
        title_a_bounds.origin.x, ws_name_bounds.origin.x,
        "indented conversation title must align with workspace name"
    );

    let first_row_top = row_a_bounds.origin.y.min(row_b_bounds.origin.y);
    let second_row_top = row_a_bounds.origin.y.max(row_b_bounds.origin.y);
    let first_row_bottom = first_row_top + px(32.0);

    assert_eq!(
        first_row_top - ws_header_bounds.bottom(),
        px(1.0),
        "first chat row should sit 1px below its workspace header"
    );
    assert_eq!(
        second_row_top - first_row_bottom,
        px(1.0),
        "adjacent chat rows should use tight 1px spacing"
    );

    // 3. Hover action buttons open menus without collapsing workspace or switching active chat.
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_b.chat_id.clone())
    );

    let ws_more_sel: &'static str =
        Box::leak(format!("ws-more:{}", ws.id.as_str()).into_boxed_str());

    click_debug(visual_cx, ws_more_sel);

    assert!(
        visual_cx.debug_bounds("sidebar-ws-menu-new-chat").is_some(),
        "clicking workspace more button must open workspace context menu"
    );
    assert!(
        !store.read_with(visual_cx, |s, _| s.is_workspace_collapsed(&ws.id)),
        "clicking workspace more button must not collapse workspace"
    );

    // Dismiss the workspace menu before interacting with chat rows underneath the popup.
    visual_cx.simulate_click(point(px(640.0), px(260.0)), Modifiers::none());

    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::POPOVER_EXIT_DURATION + Duration::from_millis(20));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("sidebar-ws-menu-new-chat").is_none());

    let chat_a_row_sel: &'static str =
        Box::leak(format!("chat-row:{}", chat_a.chat_id.as_str()).into_boxed_str());

    let chat_a_row_bounds = visual_cx
        .debug_bounds(chat_a_row_sel)
        .expect("chat row bounds");

    visual_cx.simulate_mouse_down(
        chat_a_row_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        chat_a_row_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_b.chat_id.clone()),
        "right-clicking inactive chat row must not switch active chat"
    );

    click_debug(visual_cx, "sidebar-chat-menu-rename");

    let rename_input = sidebar.read_with(visual_cx, |s, _| {
        assert!(
            s.is_renaming(),
            "rename menu action must start inline rename"
        );

        s.rename_input().clone()
    });

    let rename_slot_bounds = visual_cx
        .debug_bounds("text-input-inline-slot")
        .expect("sidebar inline rename text slot bounds");

    assert_eq!(
        rename_slot_bounds.origin.x, title_a_bounds.origin.x,
        "sidebar inline rename text must align horizontally with display title"
    );

    rename_input.read_with(visual_cx, |input, _| {
        assert_eq!(input.text(), "Sidebar Polish");
        assert_eq!(input.selected_text(), Some("Sidebar Polish"));
    });

    // Clicking outside cancels sidebar inline rename.
    visual_cx.simulate_click(point(px(640.0), px(260.0)), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(!sidebar.read_with(visual_cx, |s, _| s.is_renaming()));

    // Collapsing the Workspaces section flips logical state immediately and unmounts rows after exit.
    click_debug(visual_cx, "sidebar-workspaces-toggle");

    assert!(sidebar.read_with(visual_cx, |s, _| s.is_workspaces_section_collapsed()));

    visual_cx
        .background_executor
        .advance_clock(CollapsibleMotion::EXIT_DURATION + Duration::from_millis(60));

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds(ws_header_sel).is_none());
}

#[gpui::test]
async fn popup_menu_buttons_toggle_switch_and_reopen_cleanly(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, sidebar) =
        view.read_with(visual_cx, |v, _| (v.state().clone(), v.sidebar().clone()));

    let (ws, chat_a, chat_b) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/niumadev-menus".to_string(),
                Some("Menus".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_a = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Session Alpha".to_string()),
                cx,
            )
            .expect("create chat a");

        let chat_b = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Session Beta".to_string()),
                cx,
            )
            .expect("create chat b");

        (ws, chat_a, chat_b)
    });

    visual_cx.run_until_parked();

    let flush_popover_exit = |visual_cx: &mut VisualTestContext| {
        visual_cx
            .background_executor
            .advance_clock(OverlayMotion::POPOVER_EXIT_DURATION + Duration::from_millis(20));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    };

    // 1. Topbar PopoverMenu: 1st click opens below trigger, 2nd click dismisses, 3rd re-opens.
    let more_trigger = visual_cx
        .debug_bounds("topbar-more-menu-trigger")
        .expect("topbar more menu trigger");

    visual_cx.simulate_click(more_trigger.center(), Modifiers::none());
    visual_cx.run_until_parked();

    let rename_item = visual_cx
        .debug_bounds("topbar-rename-chat")
        .expect("topbar menu must open on 1st click");

    assert!(
        rename_item.top() >= more_trigger.bottom(),
        "topbar menu must open below its trigger without overlapping it"
    );

    visual_cx.simulate_click(more_trigger.center(), Modifiers::none());

    flush_popover_exit(visual_cx);

    assert!(
        visual_cx.debug_bounds("topbar-rename-chat").is_none(),
        "2nd click on topbar more button must dismiss the open menu"
    );

    visual_cx.simulate_click(more_trigger.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("topbar-rename-chat").is_some(),
        "3rd click on topbar more button must re-open the menu"
    );

    // 2. Clicking a sidebar menu button while topbar menu is open switches directly to the new menu.
    let ws_more_sel: &'static str =
        Box::leak(format!("ws-more:{}", ws.id.as_str()).into_boxed_str());

    let ws_more_bounds = visual_cx
        .debug_bounds(ws_more_sel)
        .expect("workspace more button bounds");

    visual_cx.simulate_click(ws_more_bounds.center(), Modifiers::none());

    flush_popover_exit(visual_cx);

    assert!(
        visual_cx.debug_bounds("topbar-rename-chat").is_none(),
        "opening sidebar menu must dismiss the open topbar menu"
    );
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.test_open_workspace_menu_id()),
        Some(ws.id.clone())
    );
    assert!(!store.read_with(visual_cx, |s, _| s.is_workspace_collapsed(&ws.id)));

    // 3. Clicking the same workspace more button a 2nd time closes it without collapsing the workspace.
    visual_cx.simulate_click(ws_more_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(!sidebar.read_with(visual_cx, |s, _| s.is_context_menu_open()));
    assert!(!store.read_with(visual_cx, |s, _| s.is_workspace_collapsed(&ws.id)));

    // 4. Switching directly between two sidebar menu trigger buttons advances open_epoch cleanly.
    let ws_add_sel: &'static str =
        Box::leak(format!("ws-add-chat:{}", ws.id.as_str()).into_boxed_str());

    let ws_add_bounds = visual_cx
        .debug_bounds(ws_add_sel)
        .expect("workspace add-chat button bounds");

    visual_cx.simulate_click(ws_more_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.test_open_workspace_menu_id()),
        Some(ws.id.clone())
    );

    let sidebar_epoch_a = sidebar.read_with(visual_cx, |s, _| s.context_menu_open_epoch());

    visual_cx.simulate_click(ws_add_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.test_open_new_tab_menu_id()),
        Some(ws.id.clone())
    );

    let sidebar_epoch_b = sidebar.read_with(visual_cx, |s, _| s.context_menu_open_epoch());

    assert!(
        sidebar_epoch_b > sidebar_epoch_a,
        "switching between sidebar menus must advance open_epoch for a fresh enter transition"
    );

    // Clicking the same workspace add-chat button a 2nd time closes its menu.
    visual_cx.simulate_click(ws_add_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(!sidebar.read_with(visual_cx, |s, _| s.is_context_menu_open()));

    // 5. Right-clicking re-pops a fresh menu with a new open_epoch even on the exact same pixel,
    //    and right-clicking another chat switches the chat context menu cleanly.
    let chat_a_row_sel: &'static str =
        Box::leak(format!("chat-row:{}", chat_a.chat_id.as_str()).into_boxed_str());

    let chat_b_row_sel: &'static str =
        Box::leak(format!("chat-row:{}", chat_b.chat_id.as_str()).into_boxed_str());

    let chat_a_row = visual_cx
        .debug_bounds(chat_a_row_sel)
        .expect("chat A row bounds");

    let chat_b_row = visual_cx
        .debug_bounds(chat_b_row_sel)
        .expect("chat B row bounds");

    visual_cx.simulate_mouse_down(chat_a_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(chat_a_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    let rc_epoch_1 = sidebar.read_with(visual_cx, |s, _| s.context_menu_open_epoch());

    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.test_open_chat_menu_id()),
        Some(chat_a.chat_id.clone())
    );

    visual_cx.simulate_mouse_down(chat_a_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(chat_a_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    let rc_epoch_2 = sidebar.read_with(visual_cx, |s, _| s.context_menu_open_epoch());

    assert!(sidebar.read_with(visual_cx, |s, _| s.is_context_menu_open()));
    assert!(rc_epoch_2 > rc_epoch_1);

    visual_cx.simulate_mouse_down(chat_b_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(chat_b_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    let rc_epoch_3 = sidebar.read_with(visual_cx, |s, _| s.context_menu_open_epoch());

    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.test_open_chat_menu_id()),
        Some(chat_b.chat_id.clone())
    );
    assert!(rc_epoch_3 > rc_epoch_2);

    // 6. Status bar PopoverMenu toggles open -> closed -> open cleanly above the gear button.
    let gear = visual_cx
        .debug_bounds("status-bar-settings-trigger")
        .expect("status bar gear trigger bounds");

    visual_cx.simulate_click(gear.center(), Modifiers::none());
    visual_cx.run_until_parked();

    let popover_bounds = visual_cx
        .debug_bounds("status-bar-popover")
        .expect("status bar popover must open on 1st click");

    assert!(
        popover_bounds.bottom() <= gear.top(),
        "status bar popover must attach above the gear trigger"
    );

    visual_cx.simulate_click(gear.center(), Modifiers::none());

    flush_popover_exit(visual_cx);

    assert!(
        visual_cx.debug_bounds("status-bar-popover").is_none(),
        "2nd click on status bar gear button must dismiss the popover"
    );

    visual_cx.simulate_click(gear.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("status-bar-popover").is_some(),
        "3rd click on status bar gear button must re-open the popover"
    );
}

#[derive(Default)]
struct MultiStepCardOutcomes {
    question: Option<QuestionDecision>,
    permissions: Vec<(String, PermissionDecision)>,
    urls: Vec<(String, UrlDecision)>,
}

struct MockWizardAndStackClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    outcomes: Arc<Mutex<MultiStepCardOutcomes>>,
}

impl TestAgentClient for MockWizardAndStackClient {
    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        _submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let tx = self.events_tx.clone();
        let outcomes = Arc::clone(&self.outcomes);

        Box::pin(async move {
            // 1. Multi-step QuestionPrompt covering single-select, boolean, optional integer, and multi-select.
            let (q_tx, q_rx) = oneshot::channel();

            let _ = tx.send(ClientEvent::QuestionRequested {
                prompt: QuestionPrompt {
                    question_request_id: "q-wizard-1".to_string(),
                    source: QuestionPromptSource::ElicitationForm,
                    delivery_mode: Default::default(),
                    source_message_id: None,
                    tool_call_id: None,
                    message: Some("Configure release options".to_string()),
                    questions: vec![
                        QuestionField {
                            id: "env".to_string(),
                            header: Some("Target".to_string()),
                            prompt: "Deploy to **staging** or `prod`?".to_string(),
                            input_type: QuestionFieldType::SingleSelect,
                            options: vec![
                                QuestionOption {
                                    id: "staging".to_string(),
                                    label: "Staging".to_string(),
                                    description: Some("Preview cluster".to_string()),
                                    recommended: Some(true),
                                },
                                QuestionOption {
                                    id: "prod".to_string(),
                                    label: "Production".to_string(),
                                    description: None,
                                    recommended: None,
                                },
                            ],
                            required: true,
                            allow_other: true,
                            other_field_id: None,
                            other_placeholder: None,
                            default_value: None,
                            min_length: None,
                            min_items: None,
                            max_items: None,
                        },
                        QuestionField {
                            id: "confirm".to_string(),
                            header: Some("Confirm".to_string()),
                            prompt: "Run smoke checks after rollout?".to_string(),
                            input_type: QuestionFieldType::Boolean,
                            options: Vec::new(),
                            required: true,
                            allow_other: false,
                            other_field_id: None,
                            other_placeholder: None,
                            default_value: None,
                            min_length: None,
                            min_items: None,
                            max_items: None,
                        },
                        QuestionField {
                            id: "retries".to_string(),
                            header: Some("Retries".to_string()),
                            prompt: "Optional retry count".to_string(),
                            input_type: QuestionFieldType::Integer,
                            options: Vec::new(),
                            required: false,
                            allow_other: false,
                            other_field_id: None,
                            other_placeholder: None,
                            default_value: None,
                            min_length: None,
                            min_items: None,
                            max_items: None,
                        },
                        QuestionField {
                            id: "checks".to_string(),
                            header: Some("Checks".to_string()),
                            prompt: "Pick exactly two verification steps".to_string(),
                            input_type: QuestionFieldType::MultiSelect,
                            options: vec![
                                QuestionOption {
                                    id: "lint".to_string(),
                                    label: "Lint".to_string(),
                                    description: None,
                                    recommended: None,
                                },
                                QuestionOption {
                                    id: "test".to_string(),
                                    label: "Unit tests".to_string(),
                                    description: None,
                                    recommended: None,
                                },
                                QuestionOption {
                                    id: "bench".to_string(),
                                    label: "Benchmarks".to_string(),
                                    description: None,
                                    recommended: None,
                                },
                            ],
                            required: true,
                            allow_other: false,
                            other_field_id: None,
                            other_placeholder: None,
                            default_value: None,
                            min_length: None,
                            min_items: Some(2),
                            max_items: Some(2),
                        },
                    ],
                    subagent_id: None,
                    subagent_label: Some("deployer".to_string()),
                },
                responder: q_tx,
            });

            let q_decision = q_rx.await.unwrap_or(QuestionDecision::Cancelled);

            outcomes.lock().question = Some(q_decision);

            // 2. Concurrent stacked PermissionPrompts (one normal + one is_question) and UrlPrompts.
            let (p1_tx, p1_rx) = oneshot::channel();
            let (p2_tx, p2_rx) = oneshot::channel();
            let (u1_tx, u1_rx) = oneshot::channel();
            let (u2_tx, u2_rx) = oneshot::channel();

            let _ = tx.send(ClientEvent::PermissionRequested {
                prompt: PermissionPrompt {
                    permission_request_id: "perm-stack-1".to_string(),
                    tool_call_id: ToolCallId::from("tc-stack-1"),
                    title: "Run cargo test".to_string(),
                    tool_type: ToolCallType::Execute,
                    is_question: false,
                    raw_input_preview: Some("cargo test".to_string()),
                    options: vec![PermissionOption {
                        option_id: "allow_a".to_string(),
                        name: "Allow A".to_string(),
                        option_type: PermissionOptionType::AllowOnce,
                        warning: Some("Runs local build scripts".to_string()),
                    }],
                    subagent_id: None,
                    subagent_label: None,
                    mcp_target: None,
                },
                responder: p1_tx,
            });

            let _ = tx.send(ClientEvent::PermissionRequested {
                prompt: PermissionPrompt {
                    permission_request_id: "perm-stack-2".to_string(),
                    tool_call_id: ToolCallId::from("tc-stack-2"),
                    title: "Proceed with cleanup?".to_string(),
                    tool_type: ToolCallType::Other,
                    is_question: true,
                    raw_input_preview: None,
                    options: vec![PermissionOption {
                        option_id: "allow_b".to_string(),
                        name: "Proceed".to_string(),
                        option_type: PermissionOptionType::AllowOnce,
                        warning: None,
                    }],
                    subagent_id: None,
                    subagent_label: Some("worker".to_string()),
                    mcp_target: None,
                },
                responder: p2_tx,
            });

            let _ = tx.send(ClientEvent::UrlRequested {
                prompt: UrlPrompt {
                    elicitation_request_id: "url-stack-1".to_string(),
                    elicitation_id: "elicit-stack-1".to_string(),
                    tool_call_id: None,
                    message: "Sign in to GitHub".to_string(),
                    url: "https://github.com/login".to_string(),
                    display_host: "github.com".to_string(),
                    subagent_id: None,
                    subagent_label: None,
                },
                responder: u1_tx,
            });

            let _ = tx.send(ClientEvent::UrlRequested {
                prompt: UrlPrompt {
                    elicitation_request_id: "url-stack-2".to_string(),
                    elicitation_id: "elicit-stack-2".to_string(),
                    tool_call_id: None,
                    message: "Sign in to Linear".to_string(),
                    url: "https://linear.app/login".to_string(),
                    display_host: "linear.app".to_string(),
                    subagent_id: None,
                    subagent_label: None,
                },
                responder: u2_tx,
            });

            let p1 = p1_rx.await.unwrap_or(PermissionDecision::Cancelled);
            let p2 = p2_rx.await.unwrap_or(PermissionDecision::Cancelled);
            let u1 = u1_rx.await.unwrap_or(UrlDecision::Cancelled);
            let u2 = u2_rx.await.unwrap_or(UrlDecision::Cancelled);

            {
                let mut guard = outcomes.lock();

                guard.permissions.push(("perm-stack-1".to_string(), p1));
                guard.permissions.push(("perm-stack-2".to_string(), p2));
                guard.urls.push(("url-stack-1".to_string(), u1));
                guard.urls.push(("url-stack-2".to_string(), u2));
            }

            let _ = tx.send(ClientEvent::AssistantTextDelta {
                delta: "Wizard and stacked cards completed.".to_string(),
            });

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }
}

#[gpui::test]
async fn question_wizard_shortcuts_collapse_validation_and_stacked_cards(cx: &mut TestAppContext) {
    init_test_app(cx);

    let dir = TempDir::new().expect("temp dir");
    let outcomes = Arc::new(Mutex::new(MultiStepCardOutcomes::default()));
    let outcomes_for_factory = Arc::clone(&outcomes);

    let bridge = AppRuntime::open_in_memory_with_factory(
        dir.path(),
        Some(simple_client_factory(move |events_tx| {
            MockWizardAndStackClient {
                events_tx,
                outcomes: Arc::clone(&outcomes_for_factory),
            }
        })),
    )
    .expect("open wizard runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("Wizard".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Wizard Chat".to_string()),
                cx,
            )
            .expect("create chat");
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Run wizard", window, cx);
        composer.submit_current(window, cx);
    });

    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("question-prompt-card").is_some()
    })
    .await;

    // Step 1/4: only step 1 options and step counter are rendered.
    assert!(visual_cx.debug_bounds("question-step-counter").is_some());
    assert!(visual_cx.debug_bounds("question-opt:env:prod").is_some());
    assert!(visual_cx.debug_bounds("question-other-box").is_some());
    assert!(
        visual_cx
            .debug_bounds("question-opt:confirm:true")
            .is_none()
    );

    let expanded_height = composer.read_with(visual_cx, |c, cx| c.desired_height(cx));

    // Esc collapses the card with a spring transition and unmounts the body once settled.
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("question-card-collapsed").is_some());
    assert!(visual_cx.debug_bounds("question-prompt-card").is_none());
    assert!(
        visual_cx.debug_bounds("question-body-reveal").is_some(),
        "question body should stay mounted while its collapse transition plays"
    );

    visual_cx
        .background_executor
        .advance_clock(CollapsibleMotion::EXIT_DURATION + Duration::from_millis(60));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("question-body-reveal").is_none(),
        "question body must unmount once collapse transition finishes"
    );

    let collapsed_height = composer.read_with(visual_cx, |c, cx| c.desired_height(cx));

    assert!(collapsed_height < expanded_height);

    // Click collapsed bar to expand back with spring reveal.
    let collapsed_bar = visual_cx
        .debug_bounds("question-card-collapsed")
        .expect("collapsed bar bounds");

    visual_cx.simulate_click(
        point(collapsed_bar.origin.x + px(40.0), collapsed_bar.center().y),
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    assert!(visual_cx.debug_bounds("question-prompt-card").is_some());
    assert!(visual_cx.debug_bounds("question-form-body").is_some());

    // Clicking anywhere on the expanded title header collapses it again, and mid-flight click expands back.
    let expanded_header = visual_cx
        .debug_bounds("question-header-toggle")
        .expect("expanded question header toggle bounds");

    visual_cx.simulate_click(
        point(
            expanded_header.origin.x + px(28.0),
            expanded_header.center().y,
        ),
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("question-card-collapsed").is_some());

    click_debug(visual_cx, "question-header-toggle");

    for _ in 0..6 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    assert!(visual_cx.debug_bounds("question-prompt-card").is_some());

    // Step 1: press "2" to pick Production and auto-advance to step 2 (Boolean).
    visual_cx.simulate_keystrokes("2");
    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(220));

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("question-opt:confirm:true")
            .is_some(),
        "picking single-select option via digit key must auto-advance to step 2 Boolean choices"
    );

    // Step 2: press "1" to pick Yes (true) and auto-advance to step 3 (Optional Integer).
    visual_cx.simulate_keystrokes("1");
    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(220));

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("question-skip-btn").is_some(),
        "optional unanswered step 3 must expose Skip button"
    );

    // Step 3: typing a non-integer shows inline validation error; clearing restores Skip.
    visual_cx.simulate_input("3.5");
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("question-validation-error")
            .is_some(),
        "non-integer input must show inline validation error"
    );

    visual_cx.simulate_keystrokes("backspace backspace backspace");
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("question-validation-error")
            .is_none()
    );

    // Skip step 3 -> step 4 (MultiSelect min 2, max 2), test Back and forward again.
    click_debug(visual_cx, "question-skip-btn");

    assert!(visual_cx.debug_bounds("question-opt:checks:lint").is_some());

    click_debug(visual_cx, "question-back-btn");

    assert!(visual_cx.debug_bounds("question-skip-btn").is_some());

    click_debug(visual_cx, "question-skip-btn");

    // Step 4: test min_items (1 selected -> error), valid (2 selected), max_items (3 selected -> error), then submit via Enter.
    visual_cx.simulate_keystrokes("1");
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("question-validation-error")
            .is_some()
    );

    visual_cx.simulate_keystrokes("2");
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("question-validation-error")
            .is_none()
    );

    visual_cx.simulate_keystrokes("3");
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("question-validation-error")
            .is_some()
    );

    visual_cx.simulate_keystrokes("3");
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("question-validation-error")
            .is_none()
    );

    visual_cx.simulate_keystrokes("enter");

    // Wait for stacked Permission + URL cards to appear together.
    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx
            .debug_bounds("permission-card:perm-stack-1")
            .is_some()
            && visual_cx
                .debug_bounds("permission-card:perm-stack-2")
                .is_some()
            && visual_cx.debug_bounds("url-cancel:url-stack-1").is_some()
            && visual_cx.debug_bounds("url-decline:url-stack-2").is_some()
    })
    .await;

    let mut expected = BTreeMap::new();

    expected.insert("env".to_string(), Value::String("prod".to_string()));
    expected.insert("confirm".to_string(), Value::Bool(true));

    expected.insert(
        "checks".to_string(),
        Value::Array(vec![
            Value::String("lint".to_string()),
            Value::String("test".to_string()),
        ]),
    );

    assert_eq!(
        outcomes.lock().question,
        Some(QuestionDecision::Accepted { answers: expected })
    );

    // Verify all 4 concurrent cards are mounted inside prompt-cards-stack simultaneously.
    assert!(visual_cx.debug_bounds("prompt-cards-stack").is_some());
    assert!(
        visual_cx
            .debug_bounds("permission-card:perm-stack-1")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("permission-card:perm-stack-2")
            .is_some()
    );
    assert!(visual_cx.debug_bounds("url-cancel:url-stack-1").is_some());
    assert!(visual_cx.debug_bounds("url-decline:url-stack-2").is_some());

    // Cancel permission 1 via X button; approve permission 2 via Proceed button.
    click_debug(visual_cx, "permission-cancel:perm-stack-1");

    click_debug(visual_cx, "permission-opt:allow_b");

    // Cancel URL 1 via X button (Cancelled), decline URL 2 via Decline button (Declined).
    wait_until(visual_cx, 40, 10, |visual_cx| {
        visual_cx.debug_bounds("url-cancel:url-stack-1").is_some()
    })
    .await;

    click_debug(visual_cx, "url-cancel:url-stack-1");

    click_debug_no_park(visual_cx, "url-decline:url-stack-2");

    wait_until(visual_cx, 100, 15, |_visual_cx| {
        outcomes.lock().urls.len() == 2
    })
    .await;

    let final_outcomes = outcomes.lock();

    assert_eq!(
        final_outcomes.permissions,
        vec![
            ("perm-stack-1".to_string(), PermissionDecision::Cancelled),
            (
                "perm-stack-2".to_string(),
                PermissionDecision::Selected {
                    option_id: "allow_b".to_string(),
                },
            ),
        ]
    );
    assert_eq!(
        final_outcomes.urls,
        vec![
            ("url-stack-1".to_string(), UrlDecision::Cancelled),
            ("url-stack-2".to_string(), UrlDecision::Declined),
        ]
    );
}

#[gpui::test]
async fn prompt_cache_expiry_shows_banner_and_confirms_before_sending(cx: &mut TestAppContext) {
    struct CacheConfirmClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        sent_prompts: Arc<Mutex<Vec<String>>>,
    }

    impl TestAgentClient for CacheConfirmClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let events_tx = self.events_tx.clone();
            let sent_prompts = Arc::clone(&self.sent_prompts);

            Box::pin(async move {
                sent_prompts.lock().push(submission.text.clone());

                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("Echo: {}", submission.text),
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let ws_dir = TempDir::new().expect("ws dir");
    let sent_prompts = Arc::new(Mutex::new(Vec::new()));
    let sent_prompts_for_factory = Arc::clone(&sent_prompts);

    let factory = simple_client_factory(move |events_tx| CacheConfirmClient {
        events_tx,
        sent_prompts: Arc::clone(&sent_prompts_for_factory),
    });

    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("in-memory bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());
    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());

    let ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            ws_dir.path().to_string_lossy().to_string(),
            Some("Cache Lab".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let claude_id = ProviderId::from("claude");

    // Configure 5-minute prompt cache TTL on Claude provider.
    store
        .update(visual_cx, |s, cx| {
            let mut provider = s
                .provider_by_id(&claude_id)
                .expect("claude provider")
                .clone();

            provider.prompt_cache_ttl = Some(PromptCacheTtl::FiveMinutes);

            s.save_provider(provider, cx)
        })
        .await
        .expect("save claude prompt cache ttl");

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(ws.id.clone()),
            Some(claude_id.clone()),
            Some("Cache Chat".to_string()),
            cx,
        )
        .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);

        (
            ws_view.active_chat_view().expect("active chat view"),
            ws_view.composer_view().clone(),
        )
    });

    // 1. Fresh chat with no prior model activity does not show the expired banner.
    assert!(
        !composer.read_with(visual_cx, |c, _| c
            .is_cache_expired_banner_visible_for_test()),
        "brand new chat must not show cache expired banner"
    );
    assert!(
        visual_cx
            .debug_bounds("composer-cache-expired-banner")
            .is_none()
    );

    // 2. Recent activity (1 minute ago < 5m TTL) stays non-expired.
    let recent_ts = now_ms().saturating_sub(60_000);

    chat_view.update(visual_cx, |pane, cx| {
        let mut slots = pane.slots().clone();

        slots.last_model_activity_at_ms = Some(recent_ts);

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat.chat_id.clone(),
                cursor: ViewCursor::default(),
                items: Vec::new(),
                slots,
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        !composer.read_with(visual_cx, |c, _| c
            .is_cache_expired_banner_visible_for_test()),
        "activity within TTL must not show cache expired banner"
    );

    let baseline_height = composer.read_with(visual_cx, |c, cx| c.desired_height(cx));

    // 3. Stale activity (10 minutes ago > 5m TTL) surfaces the warning banner and grows height.
    let stale_ts = now_ms().saturating_sub(10 * 60_000);

    chat_view.update(visual_cx, |pane, cx| {
        let mut slots = pane.slots().clone();

        slots.last_model_activity_at_ms = Some(stale_ts);

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat.chat_id.clone(),
                cursor: ViewCursor::default(),
                items: Vec::new(),
                slots,
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        composer.read_with(visual_cx, |c, _| c
            .is_cache_expired_banner_visible_for_test()),
        "activity older than TTL must display cache expired banner"
    );
    assert!(
        visual_cx
            .debug_bounds("composer-cache-expired-banner")
            .is_some(),
        "cache expired banner element must be rendered"
    );

    let expired_height = composer.read_with(visual_cx, |c, cx| c.desired_height(cx));

    assert!(
        expired_height > baseline_height,
        "expired banner must reserve additional vertical composer height"
    );

    // 4. Submitting while expired intercepts send, preserves draft, and opens warning confirmation.
    composer.update_in(visual_cx, |c, window, cx| {
        c.set_draft_text("Continue refactor", window, cx);
        c.submit_current(window, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        overlays.read_with(visual_cx, |o, _| o.is_confirm_open()),
        "expired cache submit must open confirmation modal"
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Continue refactor",
        "draft must stay intact while awaiting confirmation"
    );
    assert!(
        sent_prompts.lock().is_empty(),
        "prompt must not be dispatched before confirmation"
    );

    // 5. Cancelling confirmation dismisses dialog while preserving the draft.
    click_debug_no_park(visual_cx, "confirm-cancel:confirm-cache-expired-send");

    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(50));

    visual_cx.run_until_parked();

    assert!(!overlays.read_with(visual_cx, |o, _| o.is_confirm_open()));
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Continue refactor"
    );
    assert!(sent_prompts.lock().is_empty());

    // 6. Confirming sends the prompt, clears the draft, and refreshes model activity on completion.
    composer.update_in(visual_cx, |c, window, cx| {
        c.submit_current(window, cx);
    });

    visual_cx.run_until_parked();

    click_debug_no_park(visual_cx, "confirm-ok:confirm-cache-expired-send");

    for _ in 0..80 {
        visual_cx.run_until_parked();

        let turn_completed = chat_view.read_with(visual_cx, |pane, _| {
            pane.slots().phase == ChatPhase::Ready
                && pane
                    .slots()
                    .last_model_activity_at_ms
                    .is_some_and(|ts| ts > stale_ts)
        });

        if !sent_prompts.lock().is_empty() && turn_completed {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert_eq!(
        sent_prompts.lock().as_slice(),
        &["Continue refactor".to_string()]
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "",
        "draft must clear once confirmed send proceeds"
    );
    assert_eq!(
        chat_view.read_with(visual_cx, |pane, _| pane.slots().phase),
        ChatPhase::Ready,
        "confirmed turn must settle back to Ready"
    );
    assert!(
        chat_view.read_with(visual_cx, |pane, _| {
            pane.slots()
                .last_model_activity_at_ms
                .is_some_and(|ts| ts > stale_ts)
        }),
        "completing a fresh turn must advance last_model_activity_at_ms"
    );
    assert!(
        !composer.read_with(visual_cx, |c, _| c
            .is_cache_expired_banner_visible_for_test()),
        "completing a fresh turn must update last_model_activity_at_ms and clear expired banner"
    );
}

#[gpui::test]
async fn status_bar_tracks_live_ttft_cache_hit_rate_and_exact_throughput(cx: &mut TestAppContext) {
    struct MetricsStreamClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        release_rx: Mutex<Option<oneshot::Receiver<()>>>,
    }

    impl TestAgentClient for MetricsStreamClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let events_tx = self.events_tx.clone();
            let release_rx = self.release_rx.lock().take();

            Box::pin(async move {
                if let Some(rx) = release_rx {
                    let _ = rx.await;
                }

                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: "Streaming first token ".to_string(),
                });

                sleep(Duration::from_millis(60)).await;

                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: "and remaining response content.".to_string(),
                });

                let _ = events_tx.send(ClientEvent::TurnUsageMetrics(TurnUsageMetricsSample {
                    scope: TurnUsageMetricsScope::Turn,
                    call_id: None,
                    total_input_tokens: Some(10_000),
                    cached_read_tokens: Some(8_500),
                    cache_write_tokens: Some(500),
                    output_tokens: Some(120),
                    decode_ms: None,
                    cumulative_output_tokens: None,
                    thought_tokens: None,
                    api_ttft_ms: Some(340),
                }));

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let ws_dir = TempDir::new().expect("ws dir");
    let (release_tx, release_rx) = oneshot::channel();
    let release_slot = Mutex::new(Some(release_rx));

    let factory = simple_client_factory(move |events_tx| MetricsStreamClient {
        events_tx,
        release_rx: Mutex::new(release_slot.lock().take()),
    });

    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("in-memory bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            ws_dir.path().to_string_lossy().to_string(),
            Some("Metrics Lab".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(ws.id.clone()),
            Some(ProviderId::from("claude")),
            Some("Metrics Chat".to_string()),
            cx,
        )
        .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer, status_bar) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);

        (
            ws_view.active_chat_view().expect("active chat view"),
            ws_view.composer_view().clone(),
            ws_view.status_bar().clone(),
        )
    });

    // 1. Idle chat renders placeholder entries for all visible status bar items without pulsing.
    let initial_displays =
        status_bar.read_with(visual_cx, |bar, cx| bar.item_displays_for_test(cx));

    let initial_ttft = initial_displays
        .iter()
        .find(|(id, _)| *id == StatusBarItemId::Ttft)
        .map(|(_, d)| d.clone())
        .expect("ttft entry");

    let initial_cache = initial_displays
        .iter()
        .find(|(id, _)| *id == StatusBarItemId::CacheHitRate)
        .map(|(_, d)| d.clone())
        .expect("cache entry");

    let initial_tps = initial_displays
        .iter()
        .find(|(id, _)| *id == StatusBarItemId::TokensPerSec)
        .map(|(_, d)| d.clone())
        .expect("tps entry");

    assert_eq!(initial_ttft.label.as_ref(), "TTFT --");
    assert!(initial_ttft.is_placeholder);
    assert!(!initial_ttft.pulse);
    assert_eq!(initial_cache.label.as_ref(), "Cache --");
    assert!(initial_cache.is_placeholder);
    assert_eq!(initial_tps.label.as_ref(), "-- tok/s");
    assert!(initial_tps.is_placeholder);

    // 2. Submitting starts the turn; before first token arrives, TTFT enters pulsing waiting state.
    composer.update_in(visual_cx, |c, window, cx| {
        c.set_draft_text("Measure latency", window, cx);
        c.submit_current(window, cx);
    });

    wait_until(visual_cx, 80, 10, |visual_cx| {
        status_bar.read_with(visual_cx, |bar, cx| {
            bar.item_displays_for_test(cx)
                .into_iter()
                .find(|(id, _)| *id == StatusBarItemId::Ttft)
                .is_some_and(|(_, d)| d.pulse)
        })
    })
    .await;

    let waiting_ttft = status_bar
        .read_with(visual_cx, |bar, cx| {
            bar.item_displays_for_test(cx)
                .into_iter()
                .find(|(id, _)| *id == StatusBarItemId::Ttft)
                .map(|(_, d)| d)
        })
        .expect("waiting ttft");

    assert_eq!(waiting_ttft.label.as_ref(), "TTFT --");
    assert!(waiting_ttft.pulse);

    // 3. Release stream and usage sample; settled StatusBar reflects TTFT, Cache %, exact tok/s.
    let _ = release_tx.send(());

    wait_until(visual_cx, 100, 15, |visual_cx| {
        chat_view.read_with(visual_cx, |pane, _| {
            pane.slots().phase == ChatPhase::Ready
                && pane
                    .slots()
                    .turn_metrics
                    .as_ref()
                    .is_some_and(|m| !m.streaming && m.cache_hit_rate.is_some())
        })
    })
    .await;

    let settled_displays =
        status_bar.read_with(visual_cx, |bar, cx| bar.item_displays_for_test(cx));

    let settled_ttft = settled_displays
        .iter()
        .find(|(id, _)| *id == StatusBarItemId::Ttft)
        .map(|(_, d)| d.clone())
        .expect("settled ttft");

    let settled_cache = settled_displays
        .iter()
        .find(|(id, _)| *id == StatusBarItemId::CacheHitRate)
        .map(|(_, d)| d.clone())
        .expect("settled cache");

    let settled_tps = settled_displays
        .iter()
        .find(|(id, _)| *id == StatusBarItemId::TokensPerSec)
        .map(|(_, d)| d.clone())
        .expect("settled tps");

    assert!(!settled_ttft.is_placeholder);
    assert!(!settled_ttft.pulse);
    assert!(settled_ttft.tooltip.contains("API: 340ms"));

    assert_eq!(settled_cache.label.as_ref(), "Cache 85%");
    assert!(!settled_cache.is_placeholder);
    assert!(settled_cache.tooltip.contains("8,500 / 10,000"));
    assert!(settled_cache.tooltip.contains("500 written"));

    assert!(!settled_tps.is_placeholder);
    assert!(!settled_tps.label.starts_with('~'));
    assert!(settled_tps.tooltip.contains("120 tokens"));

    let settled_metrics = status_bar
        .read_with(visual_cx, |bar, _| bar.metrics_for_test().cloned())
        .expect("settled status bar metrics");

    assert!(!settled_metrics.streaming);
    assert_eq!(settled_metrics.api_ttft_ms, Some(340));
    assert_eq!(settled_metrics.cache_hit_rate, Some(0.85));
    assert_eq!(settled_metrics.output_tokens, Some(120));
    assert!(!settled_metrics.tokens_per_sec_estimated);

    // 4. Persisted metrics survive reload from SQLite backend_meta.
    let reloaded = bridge
        .rehydrate_state_for_test()
        .await
        .expect("hydrate initial state")
        .chats
        .into_iter()
        .find(|record| record.chat_id == chat.chat_id)
        .expect("persisted chat record");

    let cached_metrics = parse_cached_turn_metrics(&reloaded.backend_meta)
        .expect("persisted lastTurnMetrics in backend_meta");

    assert_eq!(cached_metrics.cache_hit_rate, Some(0.85));
    assert_eq!(cached_metrics.output_tokens, Some(120));
    assert_eq!(cached_metrics.api_ttft_ms, Some(340));
    assert!(!cached_metrics.streaming);
}

#[gpui::test]
async fn composer_supports_images_false_blocks_images_but_allows_file_references(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");

    fs::write(project_dir.path().join("shot.png"), TINY_PNG).expect("write png");
    fs::write(project_dir.path().join("notes.rs"), "pub fn note() {}\n").expect("write rs");

    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("ImageCapTest".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let _chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("No Images Chat".to_string()),
                cx,
            )
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let provider_id = store.read_with(visual_cx, |s, _| {
        s.providers().first().expect("provider").id.clone()
    });

    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let errors_clone = Arc::clone(&errors);

    let _sub = visual_cx.update(|_window, cx| {
        cx.subscribe(&composer, move |_composer, event, _cx| {
            if let ComposerEvent::AttachmentError { title, .. } = event {
                errors_clone.lock().push(title.to_string());
            }
        })
    });

    let slots = ViewSlots {
        phase: ChatPhase::Ready,
        supports_images: Some(false),
        ..ViewSlots::default()
    };

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws),
                provider_id,
                ProviderType::Acp,
                true,
                &slots,
                false,
            ),
            cx,
        );
    });

    visual_cx.run_until_parked();

    // Direct clipboard / byte image attachment is rejected with AttachmentError.
    composer.update(visual_cx, |composer, cx| {
        composer.attach_image_for_test(TINY_PNG.to_vec(), "image/png", cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 0);
    assert_eq!(errors.lock().len(), 1);

    // Dropping an image file + a regular source file blocks the image but attaches the file reference.
    composer.update(visual_cx, |composer, cx| {
        composer.attach_paths_for_test(
            vec![
                project_dir.path().join("shot.png"),
                project_dir.path().join("notes.rs"),
            ],
            cx,
        );
    });

    wait_until(visual_cx, 80, 15, |visual_cx| {
        composer.read_with(visual_cx, |c, _| !c.references().is_empty()) && errors.lock().len() >= 2
    })
    .await;

    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 0);
    assert_eq!(errors.lock().len(), 2);

    let refs = composer.read_with(visual_cx, |c, _| c.references().to_vec());

    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].relative_path, "notes.rs");
}

#[gpui::test]
async fn composer_model_picker_search_keyboard_nav_and_descriptions(cx: &mut TestAppContext) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("ModelPickerTest".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let _chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Model Search".to_string()),
                cx,
            )
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let provider_id = store.read_with(visual_cx, |s, _| {
        s.providers().first().expect("provider").id.clone()
    });

    let config_events: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let config_events_clone = Arc::clone(&config_events);

    let _sub = visual_cx.update(|_window, cx| {
        cx.subscribe(&composer, move |_composer, event, _cx| {
            if let ComposerEvent::SetConfigOption { config_id, value } = event {
                config_events_clone
                    .lock()
                    .push((config_id.clone(), value.clone()));
            }
        })
    });

    let seven_models = vec![
        ConfigSelectOption {
            value: "claude-opus-4".to_string(),
            name: "Claude Opus 4".to_string(),
            description: Some("Deep reasoning flagship".to_string()),
            is_custom: None,
            is_favorite: Some(true),
            is_elevated_permission: false,
        },
        ConfigSelectOption {
            value: "claude-sonnet-4".to_string(),
            name: "Claude Sonnet 4".to_string(),
            description: Some("Balanced coding workhorse".to_string()),
            is_custom: None,
            is_favorite: Some(true),
            is_elevated_permission: false,
        },
        ConfigSelectOption {
            value: "claude-haiku-4".to_string(),
            name: "Claude Haiku 4".to_string(),
            description: Some("Fast low-latency triage".to_string()),
            is_custom: None,
            is_favorite: Some(false),
            is_elevated_permission: false,
        },
        ConfigSelectOption {
            value: "gpt-5-codex".to_string(),
            name: "GPT-5 Codex".to_string(),
            description: Some("Autonomous repo refactoring".to_string()),
            is_custom: None,
            is_favorite: Some(false),
            is_elevated_permission: false,
        },
        ConfigSelectOption {
            value: "gemini-2-5-pro".to_string(),
            name: "Gemini 2.5 Pro".to_string(),
            description: Some("Long context analysis".to_string()),
            is_custom: None,
            is_favorite: Some(false),
            is_elevated_permission: false,
        },
        ConfigSelectOption {
            value: "gemini-2-5-flash".to_string(),
            name: "Gemini 2.5 Flash".to_string(),
            description: Some("Speed-optimized edits".to_string()),
            is_custom: None,
            is_favorite: Some(false),
            is_elevated_permission: false,
        },
        ConfigSelectOption {
            value: "custom-local-qwen".to_string(),
            name: "Local Qwen Coder".to_string(),
            description: Some("Offline quantized endpoint".to_string()),
            is_custom: Some(true),
            is_favorite: Some(false),
            is_elevated_permission: false,
        },
    ];

    assert_eq!(
        filter_model_options(&seven_models, "offline qwen")
            .iter()
            .map(|opt| opt.value.as_str())
            .collect::<Vec<_>>(),
        vec!["custom-local-qwen"]
    );

    let slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![ChatConfigOption::select(
            "model",
            "Model",
            "claude-opus-4",
            seven_models.clone(),
        )],
        ..ViewSlots::default()
    };

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &slots,
                false,
            ),
            cx,
        );
    });

    visual_cx.run_until_parked();

    click_debug_no_park(visual_cx, "composer-model-select");

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("composer-model-popover").is_some());
    assert!(visual_cx.debug_bounds("composer-model-search").is_some());
    assert!(
        visual_cx
            .debug_bounds("composer-model-desc:claude-opus-4")
            .is_some(),
        "model description must render inside picker rows"
    );

    // Multi-term filter matching name + description narrows visible list.
    composer.update(visual_cx, |composer, cx| {
        composer.set_model_search_query_for_test("gemini flash", cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("composer-model-opt:gemini-2-5-flash")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("composer-model-opt:claude-opus-4")
            .is_none()
    );

    // Unmatched query renders empty state.
    composer.update(visual_cx, |composer, cx| {
        composer.set_model_search_query_for_test("nonexistent-xyz", cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("composer-model-search-empty")
            .is_some()
    );

    // Clear filter and use ArrowDown + Enter to pick the second model (Claude Sonnet 4).
    composer.update(visual_cx, |composer, cx| {
        composer.set_model_search_query_for_test("", cx);
    });

    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes("down");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.model_highlight_index_for_test(cx)),
        1
    );

    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();

    assert_eq!(
        config_events.lock().as_slice(),
        &[("model".to_string(), "claude-sonnet-4".to_string())]
    );
    assert!(!composer.read_with(visual_cx, |c, cx| c.is_model_dropdown_open_for_test(cx)));

    // With <= 5 models, search input stays hidden while keyboard Up/Down/Enter still works.
    let short_slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![ChatConfigOption::select(
            "model",
            "Model",
            "claude-opus-4",
            seven_models[..3].to_vec(),
        )],
        ..ViewSlots::default()
    };

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws),
                provider_id,
                ProviderType::Claude,
                true,
                &short_slots,
                false,
            ),
            cx,
        );
    });

    visual_cx.run_until_parked();

    click_debug(visual_cx, "composer-model-select");

    assert!(visual_cx.debug_bounds("composer-model-popover").is_some());
    assert!(visual_cx.debug_bounds("composer-model-search").is_none());

    visual_cx.simulate_keystrokes("down down enter");
    visual_cx.run_until_parked();

    assert_eq!(
        config_events.lock().as_slice(),
        &[
            ("model".to_string(), "claude-sonnet-4".to_string()),
            ("model".to_string(), "claude-haiku-4".to_string()),
        ]
    );
    assert!(!composer.read_with(visual_cx, |c, cx| c.is_model_dropdown_open_for_test(cx)));
}

#[gpui::test]
async fn composer_queue_expand_drag_reorder_up_edit_and_alternate_submit(cx: &mut TestAppContext) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("QueueInteractions".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Queue Test".to_string()),
                cx,
            )
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let captured_moves: Arc<Mutex<Vec<(String, isize)>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_submits: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_steers: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let moves_clone = Arc::clone(&captured_moves);
    let submits_clone = Arc::clone(&captured_submits);
    let steers_clone = Arc::clone(&captured_steers);

    let _sub = visual_cx.update(|_window, cx| {
        cx.subscribe(&composer, move |_composer, event, _cx| match event {
            ComposerEvent::MoveQueuedPrompt { item_id, delta } => {
                moves_clone.lock().push((item_id.clone(), *delta));
            }
            ComposerEvent::SubmitPrompt { text, steer, .. } => {
                submits_clone.lock().push((text.clone(), *steer));
            }
            ComposerEvent::SteerQueuedPrompt(item_id) => {
                steers_clone.lock().push(item_id.clone());
            }
            _ => {}
        })
    });

    let long_multiline = "Line 1: review the parser edge cases carefully\nLine 2: also inspect the error recovery table and add regression tests for empty blocks";

    assert!(is_queued_item_expandable(long_multiline));
    assert!(!is_queued_item_expandable("short queued prompt"));

    let provider_id = store.read_with(visual_cx, |s, _| {
        s.providers().first().expect("provider").id.clone()
    });

    let slots = ViewSlots {
        phase: ChatPhase::Prompting,
        queued_prompts: Some(vec![
            QueuedPromptItem {
                id: "q1".to_string(),
                text: long_multiline.to_string(),
                async_question_message_id: None,
                attachments: Vec::new(),
                references: None,
                created_at_ms: 1,
                editing: Some(false),
            },
            QueuedPromptItem {
                id: "q2".to_string(),
                text: "short queued prompt".to_string(),
                async_question_message_id: None,
                attachments: Vec::new(),
                references: None,
                created_at_ms: 2,
                editing: Some(false),
            },
            QueuedPromptItem {
                id: "q3".to_string(),
                text: "last queued prompt".to_string(),
                async_question_message_id: None,
                attachments: Vec::new(),
                references: None,
                created_at_ms: 3,
                editing: Some(false),
            },
        ]),
        ..ViewSlots::default()
    };

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &slots,
                false,
            )
            .with_chat_id(chat.chat_id.clone()),
            cx,
        );
    });

    visual_cx.run_until_parked();

    // 1. Drag handles appear when queue has >1 items; expand toggle only appears on long/multiline row.
    assert!(visual_cx.debug_bounds("queued-drag-handle:0").is_some());
    assert!(visual_cx.debug_bounds("queued-expand:0").is_some());
    assert!(visual_cx.debug_bounds("queued-expand:1").is_none());
    assert!(visual_cx.debug_bounds("queued-expanded-body:0").is_none());

    let collapsed_height = composer.read_with(visual_cx, |c, cx| c.desired_height(cx));

    click_debug(visual_cx, "queued-expand:0");

    assert!(composer.read_with(visual_cx, |c, cx| c.is_queued_expanded_for_test("q1", cx)));
    assert!(visual_cx.debug_bounds("queued-expanded-body:0").is_some());

    let expanded_height = composer.read_with(visual_cx, |c, cx| c.desired_height(cx));

    assert!(
        expanded_height > collapsed_height,
        "expanding a multiline queued row must grow composer height"
    );

    click_debug(visual_cx, "queued-expand:0");

    assert!(!composer.read_with(visual_cx, |c, cx| c.is_queued_expanded_for_test("q1", cx)));
    assert!(visual_cx.debug_bounds("queued-expanded-body:0").is_none());
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.desired_height(cx)),
        collapsed_height
    );

    // 2. Drag-and-drop reorder emits exact delta from source to target index.
    composer.update(visual_cx, |composer, cx| {
        composer.handle_drop_queued_prompt_for_test("q1", 2, cx);
        composer.handle_drop_queued_prompt_for_test("q3", 0, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        captured_moves.lock().as_slice(),
        &[("q1".to_string(), 2), ("q3".to_string(), -2)]
    );

    // 3. Pressing Up on empty composer edits the last queued prompt.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("", window, cx);
        window.focus(&composer.input_focus_handle(cx), cx);
    });

    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, _| c
            .editing_queued_id_for_test()
            .map(str::to_string)),
        Some("q3".to_string())
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "last queued prompt"
    );

    // Escape cancels queued edit and restores empty draft.
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(composer.read_with(visual_cx, |c, _| c.editing_queued_id_for_test().is_none()));
    assert_eq!(composer.read_with(visual_cx, |c, cx| c.draft_text(cx)), "");

    // 4. Mod+Shift+Enter toggles opposite busy submit behavior (Queue <-> Steer) and steers #1 when empty.
    let alt_submit_keystroke = if cfg!(target_os = "macos") {
        "cmd-shift-enter"
    } else {
        "ctrl-shift-enter"
    };

    store.update(visual_cx, |store, cx| {
        store.set_busy_submit_behavior(BusySubmitBehavior::Queue, cx);
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("urgent interrupt", window, cx);
        window.focus(&composer.input_focus_handle(cx), cx);
    });

    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes(alt_submit_keystroke);
    visual_cx.run_until_parked();

    store.update(visual_cx, |store, cx| {
        store.set_busy_submit_behavior(BusySubmitBehavior::Steer, cx);
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("queue instead of steer", window, cx);
        window.focus(&composer.input_focus_handle(cx), cx);
    });

    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes(alt_submit_keystroke);
    visual_cx.run_until_parked();

    assert_eq!(
        captured_submits.lock().as_slice(),
        &[
            ("urgent interrupt".to_string(), true),
            ("queue instead of steer".to_string(), false),
        ]
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id,
                ProviderType::Claude,
                true,
                &slots,
                false,
            )
            .with_chat_id(chat.chat_id.clone()),
            cx,
        );

        composer.set_draft_text("", window, cx);
        window.focus(&composer.input_focus_handle(cx), cx);
    });

    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes(alt_submit_keystroke);
    visual_cx.run_until_parked();

    assert_eq!(captured_steers.lock().as_slice(), &["q1".to_string()]);
}

#[gpui::test]
async fn composer_builtin_slash_commands_reset_fork_resume_and_tab_complete(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("SlashWorkspace".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let first_chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Original Thread".to_string()),
                cx,
            )
            .expect("create chat")
    });

    let second_chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Pinned Sibling".to_string()),
                cx,
            )
            .expect("create sibling chat")
    });

    // Focus back on `first_chat` so it sits at index 1 in the sidebar list.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&first_chat.chat_id, cx);
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    // 1. Blank session with zero agent commands shows built-in `/new`, `/clear`, `/fork`, `/resume`,
    //    `/import`, `/btw`, and `/side` with Built-in badges.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/", window, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_some()
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.completion_item_count()),
        7
    );
    assert!(
        visual_cx
            .debug_bounds("completion-builtin-badge:new")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("completion-builtin-badge:clear")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("completion-builtin-badge:fork")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("completion-builtin-badge:resume")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("completion-builtin-badge:import")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("completion-builtin-badge:btw")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("completion-builtin-badge:side")
            .is_some()
    );

    // 2. Arrow down from `/new` to `/clear` and press Tab to complete text without executing.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.move_completion_for_test(1, cx);
        composer.complete_completion_for_test(window, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/clear"
    );
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(first_chat.chat_id.clone())
    );

    // 3. Resetting an empty chat with `/new` deletes the empty row and replaces it in place.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/new", window, cx);
        composer.submit_current(window, cx);
    });

    visual_cx.run_until_parked();

    let after_empty_reset_id = store
        .read_with(visual_cx, |s, _| s.active_chat_id().cloned())
        .expect("active chat after empty /new");

    assert_ne!(after_empty_reset_id, first_chat.chat_id);

    let chat_ids_after_empty: Vec<ChatId> = store.read_with(visual_cx, |s, _| {
        s.chats().iter().map(|c| c.chat_id.clone()).collect()
    });

    assert_eq!(
        chat_ids_after_empty,
        vec![second_chat.chat_id.clone(), after_empty_reset_id.clone()],
        "reset must replace the conversation in place without shifting sidebar tab order"
    );

    let history_after_empty = bridge
        .list_workspace_chat_history(&ws.id)
        .await
        .expect("workspace history");

    assert!(
        !history_after_empty
            .iter()
            .any(|record| record.chat_id == first_chat.chat_id),
        "resetting an empty conversation must delete it instead of cluttering history"
    );

    // 4. Persist a transcript turn, configure pending options & expired prompt cache, then run
    //    `/clear`: must bypass cache expiry confirmation, inherit options, and close old chat.
    let provider_id = store.read_with(visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|c| c.chat_id == after_empty_reset_id)
            .expect("active chat")
            .provider_id
            .clone()
    });

    let save_ttl_task = store.update(visual_cx, |store, cx| {
        let mut provider = store
            .provider_by_id(&provider_id)
            .expect("provider")
            .clone();

        provider.prompt_cache_ttl = Some(PromptCacheTtl::FiveMinutes);

        let task = store.save_provider(provider, cx);

        store
            .rename_chat(&after_empty_reset_id, Some("Important History"), cx)
            .expect("rename chat");

        task
    });

    save_ttl_task.await.expect("update ttl");

    bridge.queue_pending_mode(&after_empty_reset_id, "plan".to_string());

    bridge.queue_pending_config_option(
        &after_empty_reset_id,
        "model".to_string(),
        "claude-sonnet-4".to_string(),
    );

    bridge.queue_pending_config_option(
        &after_empty_reset_id,
        "thought_level".to_string(),
        "high".to_string(),
    );

    store.update(visual_cx, |store, _| {
        store.ensure_chat_persisted(&after_empty_reset_id);
    });

    bridge
        .seed_transcript_for_test(
            &after_empty_reset_id,
            vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-reset-1"),
                turn: 1,
                text: "Keep this in history".to_string(),
                attachments: Vec::new(),
                references: None,
                created_at_ms: now_ms(),
            }))],
        )
        .await
        .expect("seed transcript");

    let expired_slots = ViewSlots {
        phase: ChatPhase::Ready,
        last_model_activity_at_ms: Some(now_ms().saturating_sub(10 * 60 * 1_000)),
        ..ViewSlots::default()
    };

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &expired_slots,
                false,
            )
            .with_chat_id(after_empty_reset_id.clone()),
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(composer.read_with(visual_cx, |c, _| {
        c.is_cache_expired_banner_visible_for_test()
    }));

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/clear", window, cx);
        composer.submit_current(window, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        !view.read_with(visual_cx, |v, cx| v.overlays().read(cx).is_confirm_open()),
        "/clear must bypass prompt cache expiry confirmation modal"
    );

    let after_clear_id = store
        .read_with(visual_cx, |s, _| s.active_chat_id().cloned())
        .expect("active chat after /clear");

    assert_ne!(after_clear_id, after_empty_reset_id);
    assert_eq!(composer.read_with(visual_cx, |c, cx| c.draft_text(cx)), "");

    let inherited_pending = bridge
        .pending_chat_options(&after_clear_id)
        .expect("inherited pending options after /clear");

    assert_eq!(inherited_pending.mode.as_deref(), Some("plan"));
    assert!(
        inherited_pending
            .config_options
            .iter()
            .any(|(id, val)| id == "model" && val == "claude-sonnet-4")
    );
    assert!(
        inherited_pending
            .config_options
            .iter()
            .any(|(id, val)| id == "thought_level" && val == "high")
    );

    let history = bridge
        .list_workspace_chat_history(&ws.id)
        .await
        .expect("workspace history after /clear");

    let closed_entry = history
        .iter()
        .find(|record| record.chat_id == after_empty_reset_id)
        .expect("non-empty cleared chat must be saved as Closed");

    assert_eq!(closed_entry.lifecycle, ChatLifecycle::Closed);

    // 5. `/resume` opens ResumeSessionDialog showing the closed conversation and restores it.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/resume", window, cx);
        composer.submit_current(window, cx);
    });

    visual_cx.run_until_parked();

    assert!(view.read_with(visual_cx, |v, cx| {
        v.overlays().read(cx).is_resume_session_open()
    }));
    assert!(visual_cx.debug_bounds("resume-session-modal").is_some());

    let resume_dialog = view.read_with(visual_cx, |v, _| v.resume_session_dialog().clone());

    resume_dialog.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Important History", window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            resume_dialog.read_with(vcx, |d, cx| d.match_count(cx) == 1)
        })
        .await,
        "resume dialog should load closed conversation asynchronously"
    );

    assert_eq!(
        resume_dialog.read_with(visual_cx, |d, cx| d.match_count(cx)),
        1
    );

    resume_dialog.update(visual_cx, |dialog, cx| {
        dialog.activate_selected(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.active_chat_id().cloned())
                == Some(after_empty_reset_id.clone())
        })
        .await,
        "activating resume entry should reopen closed conversation"
    );

    assert!(!view.read_with(visual_cx, |v, cx| {
        v.overlays().read(cx).is_resume_session_open()
    }));
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(after_empty_reset_id.clone())
    );
    assert_eq!(
        store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .map(|c| c.chat_id.clone())
                .collect::<Vec<_>>()
        }),
        vec![second_chat.chat_id.clone(), after_empty_reset_id.clone()],
        "/resume from an empty tab must replace that tab in place without creating an extra tab"
    );

    // 6. `/fork` branches the active conversation into a new tab.
    let count_before_fork = store.read_with(visual_cx, |s, _| s.chats().len());

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/fork", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.chats().len() == count_before_fork + 1)
        })
        .await,
        "/fork should asynchronously branch active conversation into new tab"
    );

    let forked_id = store
        .read_with(visual_cx, |s, _| s.active_chat_id().cloned())
        .expect("forked active chat");

    assert_ne!(forked_id, after_empty_reset_id);
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.chats().len()),
        count_before_fork + 1
    );
}

#[gpui::test]
async fn resume_command_replaces_empty_tab_in_place_and_keeps_non_empty_tab(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("ResumeInPlace".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    // Seed two closed historical conversations in SQLite.
    let closed_first = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Saved Middle Target".to_string()),
                cx,
            )
            .expect("create first historical chat")
    });

    let closed_second = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Second Saved History".to_string()),
                cx,
            )
            .expect("create second historical chat")
    });

    for (idx, chat) in [&closed_first, &closed_second].iter().enumerate() {
        let chat_id = chat.chat_id.clone();

        store.update(visual_cx, |store, _| {
            store.ensure_chat_persisted(&chat_id);
        });

        bridge
            .seed_transcript_for_test(
                &chat_id,
                vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
                    id: TranscriptItemId::from(format!("u-hist-{idx}")),
                    turn: 1,
                    text: format!("Historical message {idx}"),
                    attachments: Vec::new(),
                    references: None,
                    created_at_ms: now_ms(),
                }))],
            )
            .await
            .expect("seed historical transcript");

        store.update(visual_cx, |store, cx| {
            store
                .close_chat_tab(&chat_id, cx)
                .expect("close historical chat");
        });
    }

    // Create 3 open tabs: [tab_top, empty_mid, tab_bottom].
    let tab_bottom = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Bottom Open Chat".to_string()),
                cx,
            )
            .expect("create bottom tab")
    });

    store.update(visual_cx, |store, _| {
        store.ensure_chat_persisted(&tab_bottom.chat_id);
    });

    let empty_mid = store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("create middle empty tab")
    });

    let tab_top = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Top Open Chat".to_string()),
                cx,
            )
            .expect("create top tab")
    });

    store.update(visual_cx, |store, cx| {
        store.select_chat(&empty_mid.chat_id, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .map(|c| c.chat_id.clone())
                .collect::<Vec<_>>()
        }),
        vec![
            tab_top.chat_id.clone(),
            empty_mid.chat_id.clone(),
            tab_bottom.chat_id.clone(),
        ]
    );

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let resume_dialog = view.read_with(visual_cx, |v, _| v.resume_session_dialog().clone());

    // 1. `/resume` in empty middle tab replaces `empty_mid` at exact index 1 and deletes it from DB.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/resume", window, cx);
        composer.submit_current(window, cx);
    });

    visual_cx.run_until_parked();

    resume_dialog.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Saved Middle Target", window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            resume_dialog.read_with(vcx, |d, cx| d.match_count(cx) == 1)
        })
        .await,
        "resume dialog must list Saved Middle Target"
    );

    resume_dialog.update(visual_cx, |dialog, cx| {
        dialog.activate_selected(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.active_chat_id().cloned())
                == Some(closed_first.chat_id.clone())
        })
        .await,
        "activating Saved Middle Target must open it"
    );

    assert_eq!(
        store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .map(|c| c.chat_id.clone())
                .collect::<Vec<_>>()
        }),
        vec![
            tab_top.chat_id.clone(),
            closed_first.chat_id.clone(),
            tab_bottom.chat_id.clone(),
        ],
        "resumed chat must occupy the exact tab slot of the replaced empty chat"
    );

    let history_after_replace = bridge
        .list_workspace_chat_history(&ws.id)
        .await
        .expect("workspace history after in-place resume");

    assert!(
        !history_after_replace
            .iter()
            .any(|record| record.chat_id == empty_mid.chat_id),
        "replaced empty chat must not remain as a stray history entry in SQLite"
    );

    // 2. `/resume` from a non-empty chat (`closed_first`, which has persisted transcript items)
    //    must open `closed_second` in a NEW tab without closing `closed_first`.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/resume", window, cx);
        composer.submit_current(window, cx);
    });

    visual_cx.run_until_parked();

    resume_dialog.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Second Saved History", window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            resume_dialog.read_with(vcx, |d, cx| d.match_count(cx) == 1)
        })
        .await,
        "resume dialog must list Second Saved History"
    );

    resume_dialog.update(visual_cx, |dialog, cx| {
        dialog.activate_selected(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.active_chat_id().cloned())
                == Some(closed_second.chat_id.clone())
        })
        .await,
        "activating Second Saved History must open it"
    );

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.chats().len()),
        4,
        "/resume from a non-empty chat must open a new tab instead of replacing the current tab"
    );
    assert!(
        store.read_with(visual_cx, |s, _| s.has_open_chat(&closed_first.chat_id)),
        "non-empty source chat must remain open"
    );

    // 3. `/resume` from a fresh empty tab targeting an ALREADY-OPEN chat switches to it
    //    and discards the empty tab instead of leaving it behind.
    let empty_for_existing = store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("create empty tab for already-open target")
    });

    visual_cx.run_until_parked();

    assert_eq!(store.read_with(visual_cx, |s, _| s.chats().len()), 5);

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/resume", window, cx);
        composer.submit_current(window, cx);
    });

    visual_cx.run_until_parked();

    resume_dialog.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Bottom Open Chat", window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            resume_dialog.read_with(vcx, |d, cx| d.match_count(cx) == 1)
        })
        .await,
        "resume dialog must list Bottom Open Chat"
    );

    resume_dialog.update(visual_cx, |dialog, cx| {
        dialog.activate_selected(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.active_chat_id().cloned() == Some(tab_bottom.chat_id.clone())
                    && !s.has_open_chat(&empty_for_existing.chat_id)
            })
        })
        .await,
        "resuming an already-open chat from an empty tab must switch to it and discard the empty tab"
    );

    assert_eq!(store.read_with(visual_cx, |s, _| s.chats().len()), 4);

    // 4. Selecting the empty tab itself in `/resume` must keep it open and active.
    let empty_self = store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("create empty tab for self-select")
    });

    let self_task = store.update(visual_cx, |store, cx| {
        store.reopen_chat_from_history_replacing_empty(
            &empty_self.chat_id,
            Some(&empty_self.chat_id),
            cx,
        )
    });

    self_task.await.expect("self resume succeeds");

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(empty_self.chat_id.clone())
    );
    assert!(store.read_with(visual_cx, |s, _| s.has_open_chat(&empty_self.chat_id)));
}

#[gpui::test]
async fn codex_skill_completion_slash_merge_toggle_and_prestart_cache(cx: &mut TestAppContext) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("temp data dir");
    let project_dir = TempDir::new().expect("temp project dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("CodexSkillsWorkspace".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                Some(ProviderId::from("codex")),
                Some("Codex Session".to_string()),
                cx,
            )
            .expect("create codex chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);

        (
            ws_view.active_chat_view().expect("chat view"),
            ws_view.composer_view().clone(),
        )
    });

    // Inject a command with argument_hint and a Codex skill into the active chat slots.
    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 0,
                to_revision: 1,
                ops: vec![ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::Commands(vec![
                        SlashCommand::command("review", "Review current diff")
                            .with_argument_hint(Some("[branch]".to_string())),
                        SlashCommand::skill(
                            "review-pr",
                            "Review pull request",
                            Some("/skills/review-pr/SKILL.md".to_string()),
                        ),
                    ]),
                }],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    // 1. Default (`codex_merge_skills_in_slash == false`): `/` hides Codex skills and shows hints.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/", window, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("completion-arg-hint:review")
            .is_some(),
        "argument_hint should render next to /review"
    );
    assert!(
        visual_cx
            .debug_bounds("completion-skill-badge:review-pr")
            .is_none(),
        "Codex skills must stay hidden from / menu by default"
    );

    // 2. Native `$` trigger inline shows Codex skills and replaces `$rev` with `$review-pr `.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Please run $rev", window, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("completion-skill-badge:review-pr")
            .is_some(),
        "inline $ trigger should show Codex skill row with Skill badge"
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.confirm_completion_for_test(window, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Please run $review-pr "
    );
    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_none()
    );

    // Numeric currency and unmatched env-var names must not trap Enter with a skill popup.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Budget is $100", window, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_none()
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Check $UNKNOWN_VAR", window, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_none()
    );

    // 3. Toggling `codex_merge_skills_in_slash` live updates open `/` popup and inserts `$skill `.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/", window, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("completion-skill-badge:review-pr")
            .is_none()
    );

    store.update(visual_cx, |store, cx| {
        store.set_merge_provider_skills_in_slash(true, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("completion-skill-badge:review-pr")
            .is_some(),
        "enabling merge toggle must immediately expose Codex skills in open / popup"
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/review-p", window, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.completion_item_count()),
        1
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.confirm_completion_for_test(window, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "$review-pr ",
        "selecting a Codex skill from / menu must insert native $skill-name syntax"
    );

    // 4. Fresh prestart Codex tab in the same workspace inherits cached commands and skills.
    let _fresh_chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                Some(ProviderId::from("codex")),
                Some("Fresh Prestart Codex".to_string()),
                cx,
            )
            .expect("create fresh codex chat")
    });

    visual_cx.run_until_parked();

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("$", window, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("completion-skill-badge:review-pr")
            .is_some(),
        "fresh prestart tab must expose cached workspace skills before starting agent"
    );
}

#[gpui::test]
async fn theme_contrast_non_active_workspace_provider_and_shortcut_recording_pause_hotkeys(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let ws_a_dir = TempDir::new().expect("ws a dir");
    let ws_b_dir = TempDir::new().expect("ws b dir");

    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open bridge");

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    // 1. ThemeContrast persists in SQLite preferences and rehydrates into a fresh AppState.
    store.update(visual_cx, |store, cx| {
        store.set_contrast(ThemeContrast::Strong, cx);
    });

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.contrast()),
        ThemeContrast::Strong
    );

    let hydrated = bridge
        .rehydrate_state_for_test()
        .await
        .expect("hydrate state");

    let rehydrated_store = visual_cx.update(|window, cx| {
        cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, window.appearance(), cx))
    });

    assert_eq!(
        rehydrated_store.read_with(visual_cx, |s, _| s.contrast()),
        ThemeContrast::Strong,
        "ThemeContrast::Strong must survive store rehydration"
    );

    // 2. Creating a chat on a non-active workspace uses that workspace's default provider.
    let provider_ids: Vec<ProviderId> = store.read_with(visual_cx, |s, _| {
        s.providers()
            .iter()
            .filter(|p| p.enabled)
            .map(|p| p.id.clone())
            .collect()
    });

    assert!(
        provider_ids.len() >= 2,
        "need at least two enabled providers"
    );

    let provider_a = provider_ids[0].clone();
    let provider_b = provider_ids[1].clone();

    let mut ws_a = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                ws_a_dir.path().to_string_lossy().to_string(),
                Some("Workspace A".to_string()),
                cx,
            )
            .expect("add workspace A")
    });

    let mut ws_b = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                ws_b_dir.path().to_string_lossy().to_string(),
                Some("Workspace B".to_string()),
                cx,
            )
            .expect("add workspace B")
    });

    ws_a.default_provider_id = Some(provider_a.clone());
    ws_b.default_provider_id = Some(provider_b.clone());

    store.update(visual_cx, |store, cx| {
        store.update_workspace(ws_a.clone(), cx).expect("save ws A");
        store.update_workspace(ws_b.clone(), cx).expect("save ws B");
        store.select_workspace(&ws_a.id, cx);
    });

    let created_in_b = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws_b.id.clone()),
                None,
                Some("Inactive WS Chat".to_string()),
                cx,
            )
            .expect("create chat in non-active workspace B")
    });

    assert_eq!(
        created_in_b.provider_id, provider_b,
        "non-active workspace + must inherit target workspace's default provider"
    );

    // 3. Shortcut recording intercepts already-bound global hotkeys without firing them.
    let initial_sidebar_open = store.read_with(visual_cx, |s, _| s.sidebar_open());

    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());

    overlays.update(visual_cx, |o, cx| o.open_settings(cx));

    visual_cx.run_until_parked();

    let settings_dialog = view.read_with(visual_cx, |v, _| v.settings_dialog().clone());

    settings_dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Shortcuts, cx);
    });

    visual_cx.run_until_parked();

    settings_dialog.update(visual_cx, |d, cx| {
        d.scroll_to_offset_y_for_test(px(260.0), cx);
    });

    visual_cx.run_until_parked();

    click_debug(visual_cx, "shortcut-record:nav.quickSearch");

    let toggle_sidebar_keystroke = visual_cx.update(|_window, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd-b"
        } else {
            "ctrl-b"
        }
    });

    visual_cx.simulate_keystrokes(toggle_sidebar_keystroke);
    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.sidebar_open()),
        initial_sidebar_open,
        "pressing global ToggleSidebar shortcut during recording must not toggle sidebar"
    );

    let recorded_quick_search = store.read_with(visual_cx, |s, _| {
        s.preferences()
            .keybindings
            .get(ACTION_NAV_QUICK_SEARCH)
            .cloned()
            .flatten()
    });

    assert_eq!(
        recorded_quick_search.as_deref(),
        Some("secondary-b"),
        "already-bound global shortcut must be captured as the recorded binding"
    );
}

#[gpui::test]
async fn sidebar_new_tab_menu_and_workspace_default_provider_resolution(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, sidebar, overlays) = view.read_with(visual_cx, |v, _| {
        (v.state().clone(), v.sidebar().clone(), v.overlays().clone())
    });

    let (ws_a, ws_b, claude_id, codex_id) = store.update(visual_cx, |store, cx| {
        let claude_id = ProviderId::from("claude");
        let codex_id = ProviderId::from("codex");

        let mut ws_a = store
            .add_workspace(
                "/tmp/niumadev-ws-a".to_string(),
                Some("Alpha".to_string()),
                cx,
            )
            .expect("add ws_a");

        ws_a.default_provider_id = Some(claude_id.clone());

        let ws_a = store.update_workspace(ws_a, cx).expect("update ws_a");

        let mut ws_b = store
            .add_workspace(
                "/tmp/niumadev-ws-b".to_string(),
                Some("Beta".to_string()),
                cx,
            )
            .expect("add ws_b");

        ws_b.default_provider_id = Some(codex_id.clone());

        let ws_b = store.update_workspace(ws_b, cx).expect("update ws_b");

        // Keep ws_b active, then create a chat in non-active ws_a with provider_id = None.
        // Bug 9.2 regression check: ws_a must inherit ws_a's default provider (claude), not ws_b's.
        let chat_a = store
            .create_chat(
                Some(ws_a.id.clone()),
                None,
                Some("Alpha Default".to_string()),
                cx,
            )
            .expect("create chat in non-active ws_a");

        assert_eq!(
            chat_a.provider_id, claude_id,
            "creating chat in non-active workspace must use that workspace's default provider"
        );

        let profiles = vec![
            TerminalProfile {
                id: TerminalProfileId::from("pwsh"),
                name: "PowerShell".to_string(),
                command: "/nonexistent/pwsh".to_string(),
                args: Vec::new(),
                starting_directory: None,
                env: BTreeMap::new(),
                icon: TerminalProfileIcon::Powershell,
                hidden: false,
                source: TerminalProfileSource::Detected,
                color_scheme_id: None,
            },
            TerminalProfile {
                id: TerminalProfileId::from("git-bash"),
                name: "Git Bash".to_string(),
                command: "/nonexistent/bash".to_string(),
                args: Vec::new(),
                starting_directory: None,
                env: BTreeMap::new(),
                icon: TerminalProfileIcon::Bash,
                hidden: false,
                source: TerminalProfileSource::Detected,
                color_scheme_id: None,
            },
            TerminalProfile {
                id: TerminalProfileId::from("cmd"),
                name: "Command Prompt".to_string(),
                command: "/nonexistent/cmd".to_string(),
                args: Vec::new(),
                starting_directory: None,
                env: BTreeMap::new(),
                icon: TerminalProfileIcon::Cmd,
                hidden: false,
                source: TerminalProfileSource::Detected,
                color_scheme_id: None,
            },
        ];

        store.set_detected_terminal_profiles(profiles, cx);

        store.patch_terminal_preferences(
            TerminalPreferencesPatch {
                default_profile_id: FieldPatch::Set(TerminalProfileId::from("git-bash")),
                ..TerminalPreferencesPatch::default()
            },
            cx,
        );

        (ws_a, ws_b, claude_id, codex_id)
    });

    visual_cx.run_until_parked();

    // Open NewTabMenu on ws_b and verify only the 3 expected items render:
    // New Chat Tab, the default terminal profile, and Manage Terminal Profiles.
    let plus_b_sel: &'static str =
        Box::leak(format!("ws-add-chat:{}", ws_b.id.as_str()).into_boxed_str());

    let plus_b_bounds = visual_cx
        .debug_bounds(plus_b_sel)
        .expect("ws_b plus button bounds");

    visual_cx.simulate_click(plus_b_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.test_open_new_tab_menu_id()),
        Some(ws_b.id.clone())
    );

    let new_chat_bounds = visual_cx
        .debug_bounds("sidebar-new-tab-chat")
        .expect("New Chat Tab item in NewTabMenu");

    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-provider:claude")
            .is_none(),
        "NewTabMenu must not list individual provider entries"
    );
    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-provider:codex")
            .is_none(),
        "NewTabMenu must not list individual provider entries"
    );
    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-terminal:git-bash")
            .is_some(),
        "NewTabMenu must show the default terminal profile"
    );
    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-terminal:pwsh")
            .is_none(),
        "NewTabMenu must not show non-default terminal profiles"
    );
    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-terminal:cmd")
            .is_none(),
        "NewTabMenu must not show non-default terminal profiles"
    );
    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-terminal-default")
            .is_none(),
        "NewTabMenu must not show generic terminal fallback when a default profile exists"
    );
    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-manage-terminals")
            .is_some(),
        "NewTabMenu must show Manage Terminal Profiles"
    );

    // 1. Clicking New Chat Tab creates a chat using ws_b's default provider (codex).
    visual_cx.simulate_click(new_chat_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    store.read_with(visual_cx, |store, _| {
        let active = store.active_chat().expect("newly created chat active");

        assert_eq!(active.workspace_id, ws_b.id);
        assert_eq!(active.provider_id, codex_id);
        assert_ne!(active.provider_id, claude_id);
    });

    // 2. Re-open NewTabMenu and click the default terminal profile to open a terminal tab.
    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::POPOVER_EXIT_DURATION + Duration::from_millis(20));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let plus_b_bounds = visual_cx
        .debug_bounds(plus_b_sel)
        .expect("ws_b plus button bounds");

    visual_cx.simulate_click(plus_b_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    click_debug(visual_cx, "sidebar-new-tab-terminal:git-bash");

    store.read_with(visual_cx, |store, _| {
        let active_term = store
            .active_terminal()
            .expect("newly created terminal tab active");

        assert_eq!(active_term.workspace_id, ws_b.id);
        assert_eq!(
            active_term.profile_id,
            Some(TerminalProfileId::from("git-bash"))
        );
    });

    // 3. Re-open NewTabMenu and click Manage Terminal Profiles to open Terminal settings.
    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::POPOVER_EXIT_DURATION + Duration::from_millis(20));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    click_debug_no_park(visual_cx, plus_b_sel);

    visual_cx.run_until_parked();

    click_debug(visual_cx, "sidebar-new-tab-manage-terminals");

    assert!(
        overlays.read_with(visual_cx, |o, _| o.is_settings_open()),
        "clicking Manage Terminal Profiles must open settings"
    );

    overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));

    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(50));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    // 4. When no terminal profiles exist, NewTabMenu falls back to the generic Terminal item.
    store.update(visual_cx, |store, cx| {
        store.set_detected_terminal_profiles(Vec::new(), cx);
    });

    visual_cx.run_until_parked();

    click_debug(visual_cx, plus_b_sel);

    assert!(visual_cx.debug_bounds("sidebar-new-tab-chat").is_some());
    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-terminal-default")
            .is_some(),
        "NewTabMenu must show generic Terminal fallback when no profiles are available"
    );
    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-manage-terminals")
            .is_some()
    );

    assert_eq!(ws_a.default_provider_id, Some(claude_id));
}

#[gpui::test]
async fn sidebar_workspace_and_chat_reorder_persists_across_rehydration(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (ws_1, ws_2, chat_1, chat_2, chat_3) = store.update(visual_cx, |store, cx| {
        let ws_1 = store
            .add_workspace(
                "/tmp/niumadev-order-1".to_string(),
                Some("One".to_string()),
                cx,
            )
            .expect("add ws_1");

        let ws_2 = store
            .add_workspace(
                "/tmp/niumadev-order-2".to_string(),
                Some("Two".to_string()),
                cx,
            )
            .expect("add ws_2");

        let chat_1 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("First".to_string()), cx)
            .expect("chat_1");

        let chat_2 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("Second".to_string()), cx)
            .expect("chat_2");

        let chat_3 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("Third".to_string()), cx)
            .expect("chat_3");

        store.ensure_chat_persisted(&chat_1.chat_id);
        store.ensure_chat_persisted(&chat_2.chat_id);
        store.ensure_chat_persisted(&chat_3.chat_id);

        // Initial order in ws_1 is newest-first: [chat_3, chat_2, chat_1].
        store
            .reorder_workspace(&ws_2.id, &ws_1.id, cx)
            .expect("reorder workspaces");

        store.reorder_chat_in_workspace(&ws_1.id, &chat_1.chat_id, &chat_3.chat_id, cx);

        (ws_1, ws_2, chat_1, chat_2, chat_3)
    });

    visual_cx.run_until_parked();

    store.read_with(visual_cx, |store, _| {
        let ws_ids: Vec<WorkspaceId> = store.workspaces().iter().map(|w| w.id.clone()).collect();

        let ws1_chat_ids: Vec<ChatId> = store
            .chats()
            .iter()
            .filter(|c| c.workspace_id == ws_1.id)
            .map(|c| c.chat_id.clone())
            .collect();

        assert_eq!(ws_ids, vec![ws_2.id.clone(), ws_1.id.clone()]);
        assert_eq!(
            ws1_chat_ids,
            vec![
                chat_1.chat_id.clone(),
                chat_3.chat_id.clone(),
                chat_2.chat_id.clone(),
            ]
        );
    });

    // Rehydrate a fresh AppState from the same SQLite bridge and confirm both orders persist.
    let hydrated = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate shell state");

    let rehydrated_store = visual_cx.update(|window, cx| {
        use gpui::AppContext as _;

        let appearance = window.appearance();

        cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, appearance, cx))
    });

    rehydrated_store.read_with(visual_cx, |store, _| {
        let ws_ids: Vec<WorkspaceId> = store.workspaces().iter().map(|w| w.id.clone()).collect();

        let ws1_chat_ids: Vec<ChatId> = store
            .chats()
            .iter()
            .filter(|c| c.workspace_id == ws_1.id)
            .map(|c| c.chat_id.clone())
            .collect();

        assert_eq!(ws_ids, vec![ws_2.id.clone(), ws_1.id.clone()]);
        assert_eq!(
            ws1_chat_ids,
            vec![
                chat_1.chat_id.clone(),
                chat_3.chat_id.clone(),
                chat_2.chat_id.clone(),
            ]
        );
    });
}

#[gpui::test]
async fn sidebar_workspace_context_menu_rename_settings_history_and_bulk_actions(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays, sidebar, settings_dialog, project_history) =
        view.read_with(visual_cx, |v, _| {
            (
                v.state().clone(),
                v.overlays().clone(),
                v.sidebar().clone(),
                v.settings_dialog().clone(),
                v.project_history().clone(),
            )
        });

    let (ws, chat_a, chat_b) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/niumadev-ws-menu".to_string(),
                Some("Original Project".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_a = store
            .create_chat(Some(ws.id.clone()), None, Some("Task One".to_string()), cx)
            .expect("chat_a");

        let chat_b = store
            .create_chat(Some(ws.id.clone()), None, Some("Task Two".to_string()), cx)
            .expect("chat_b");

        store.ensure_chat_persisted(&chat_a.chat_id);
        store.ensure_chat_persisted(&chat_b.chat_id);

        (ws, chat_a, chat_b)
    });

    visual_cx.run_until_parked();

    let ws_more_sel: &'static str =
        Box::leak(format!("ws-more:{}", ws.id.as_str()).into_boxed_str());

    // 1. Inline workspace rename via workspace context menu.
    let ws_more_bounds = visual_cx
        .debug_bounds(ws_more_sel)
        .expect("workspace more button");

    visual_cx.simulate_click(ws_more_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    click_debug(visual_cx, "sidebar-ws-menu-rename");

    assert!(sidebar.read_with(visual_cx, |s, _| s.is_renaming_workspace()));

    let rename_input = sidebar.read_with(visual_cx, |s, _| s.rename_input().clone());

    visual_cx.update(|window, cx| {
        rename_input.update(cx, |input, cx| {
            input.set_text("Renamed Project", window, cx);
        });
    });

    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.workspaces()[0].name.clone()),
        "Renamed Project"
    );

    // Committing sidebar inline rename must restore focus so workspace shortcuts still work.
    let mod_prefix = visual_cx.update(|_w, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd"
        } else {
            "ctrl"
        }
    });

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    visual_cx.run_until_parked();

    let active_chat_view = view
        .read_with(visual_cx, |v, cx| {
            v.workspace_view().read(cx).active_chat_view_for_test()
        })
        .expect("active chat view after sidebar rename");

    assert!(
        active_chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "FindInChat shortcut must still work immediately after committing sidebar inline rename"
    );

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(!active_chat_view.read_with(visual_cx, |p, _| p.is_find_open()));

    // 2. Project Settings deep-link opens Settings directly on Workspaces section.
    let ws_more_bounds = visual_cx
        .debug_bounds(ws_more_sel)
        .expect("workspace more button after rename");

    visual_cx.simulate_click(ws_more_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    click_debug(visual_cx, "sidebar-ws-menu-settings");

    assert!(overlays.read_with(visual_cx, |o, _| o.is_settings_open()));
    assert!(settings_dialog.read_with(visual_cx, |d, _| d.is_workspaces_section_for_test()));

    overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));

    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(20));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    // 3. Hibernate All Tabs prompts confirmation when a workspace chat is busy.
    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&chat_a.chat_id, ChatPhase::Prompting, cx);
    });

    visual_cx.run_until_parked();

    let ws_more_bounds = visual_cx
        .debug_bounds(ws_more_sel)
        .expect("workspace more button for hibernate all");

    visual_cx.simulate_click(ws_more_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    click_debug(visual_cx, "sidebar-ws-menu-hibernate-all");

    click_debug(visual_cx, "confirm-ok:confirm-hibernate-workspace-chats");

    store.read_with(visual_cx, |store, _| {
        assert!(store.chats().iter().all(|c| c.hibernated));
    });

    // 4. Close All Tabs moves open chats out of the sidebar; Project History can reopen them.
    click_debug_no_park(visual_cx, ws_more_sel);

    visual_cx.run_until_parked();

    click_debug(visual_cx, "sidebar-ws-menu-close-all");

    assert!(store.read_with(visual_cx, |s, _| s.chats().is_empty()));

    click_debug(visual_cx, ws_more_sel);

    click_debug(visual_cx, "sidebar-ws-menu-history");

    assert!(overlays.read_with(visual_cx, |o, _| o.is_project_history_open()));
    assert!(
        pump_until(visual_cx, |vcx| {
            project_history.read_with(vcx, |h, cx| h.visible_record_count(cx) == 2)
        })
        .await,
        "project history dialog should asynchronously load closed records"
    );
    assert_eq!(
        project_history.read_with(visual_cx, |h, cx| h.visible_record_count(cx)),
        2
    );

    visual_cx.update(|window, cx| {
        project_history.update(cx, |dialog, cx| {
            dialog.set_query_for_test("Task Two", window, cx);
        });
    });

    visual_cx.run_until_parked();

    assert_eq!(
        project_history.read_with(visual_cx, |h, cx| h.visible_record_count(cx)),
        1
    );

    let reopen_sel: &'static str =
        Box::leak(format!("project-history-open:{}", chat_b.chat_id.as_str()).into_boxed_str());

    click_debug(visual_cx, reopen_sel);

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |store, _| {
                store.chats().len() == 1 && store.active_chat_id() == Some(&chat_b.chat_id)
            })
        })
        .await,
        "reopening chat from project history should complete asynchronously"
    );

    store.read_with(visual_cx, |store, _| {
        assert_eq!(store.chats().len(), 1);
        assert_eq!(store.active_chat_id(), Some(&chat_b.chat_id));
    });
}

#[gpui::test]
async fn sidebar_chat_row_indicators_and_lifecycle_menus(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays) =
        view.read_with(visual_cx, |v, _| (v.state().clone(), v.overlays().clone()));

    let (ws, parent_chat, fork_task) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/niumadev-chat-menus".to_string(),
                Some("Indicators".to_string()),
                cx,
            )
            .expect("add workspace");

        let parent = store
            .create_chat(Some(ws.id.clone()), None, Some("Parent".to_string()), cx)
            .expect("parent chat");

        let fork_task = store.fork_chat(&parent.chat_id, cx);

        store.set_chat_external_update(&parent.chat_id, true, cx);

        (ws, parent, fork_task)
    });

    let forked_chat = fork_task.await.expect("forked chat");

    store.update(visual_cx, |store, cx| {
        store.sync_chat_updated_at(&forked_chat.chat_id, now_ms(), cx);
    });

    visual_cx.run_until_parked();

    // 1. Verify fork icon, external update dot, and hover archive button render,
    //    while provider icon and three-dot more button are omitted from chat rows.
    let provider_icon_sel: &'static str = Box::leak(
        format!("chat-row-provider-icon:{}", parent_chat.chat_id.as_str()).into_boxed_str(),
    );

    let more_btn_sel: &'static str =
        Box::leak(format!("chat-row-more:{}", parent_chat.chat_id.as_str()).into_boxed_str());

    let fork_icon_sel: &'static str =
        Box::leak(format!("chat-row-fork:{}", forked_chat.chat_id.as_str()).into_boxed_str());

    let ext_dot_sel: &'static str = Box::leak(
        format!("chat-row-external-dot:{}", parent_chat.chat_id.as_str()).into_boxed_str(),
    );

    let archive_btn_sel: &'static str =
        Box::leak(format!("chat-row-archive:{}", forked_chat.chat_id.as_str()).into_boxed_str());

    assert!(visual_cx.debug_bounds(provider_icon_sel).is_none());
    assert!(visual_cx.debug_bounds(more_btn_sel).is_none());
    assert!(visual_cx.debug_bounds(fork_icon_sel).is_some());
    assert!(visual_cx.debug_bounds(ext_dot_sel).is_some());
    assert!(visual_cx.debug_bounds(archive_btn_sel).is_some());

    // 2. Hibernating a busy chat via right-click context menu prompts confirmation.
    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&parent_chat.chat_id, ChatPhase::Prompting, cx);
    });

    visual_cx.run_until_parked();

    let parent_row_sel: &'static str =
        Box::leak(format!("chat-row:{}", parent_chat.chat_id.as_str()).into_boxed_str());

    let parent_row = visual_cx
        .debug_bounds(parent_row_sel)
        .expect("parent chat row");

    visual_cx.simulate_mouse_down(parent_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(parent_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    click_debug(visual_cx, "sidebar-chat-menu-hibernate");

    click_debug(visual_cx, "confirm-ok:confirm-hibernate-chat");

    assert!(store.read_with(visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|c| c.chat_id == parent_chat.chat_id)
            .expect("parent exists")
            .hibernated
    }));

    // 3. Hover Archive button removes the forked chat from open tabs while keeping it in history.
    click_debug(visual_cx, archive_btn_sel);

    let archive_bridge = store.read_with(visual_cx, |store, _| {
        assert!(
            !store
                .chats()
                .iter()
                .any(|c| c.chat_id == forked_chat.chat_id)
        );

        store.runtime().clone()
    });

    let history = archive_bridge
        .list_workspace_chat_history(&ws.id)
        .await
        .expect("history records");

    let archived = history
        .iter()
        .find(|r| r.chat_id == forked_chat.chat_id)
        .expect("archived record still persisted");

    assert_eq!(archived.lifecycle, ChatLifecycle::Archived);

    // 4. Right-click Close Tab respects confirm_before_close_tab preference when enabled.
    store.update(visual_cx, |store, cx| {
        store.set_confirm_before_close_tab(true, cx);
    });

    visual_cx.run_until_parked();

    let parent_row = visual_cx
        .debug_bounds(parent_row_sel)
        .expect("parent chat row for close tab");

    visual_cx.simulate_mouse_down(parent_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(parent_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    click_debug(visual_cx, "sidebar-chat-menu-close");

    assert!(overlays.read_with(visual_cx, |o, _| o.is_confirm_open()));

    click_debug(visual_cx, "confirm-ok:confirm-close-chat");

    assert!(store.read_with(visual_cx, |s, _| s.chats().is_empty()));
}

#[gpui::test]
async fn hibernated_chat_persists_across_restart_closes_and_resumes_with_background_warmup(
    cx: &mut TestAppContext,
) {
    use tokio::sync::Notify;

    init_test_app(cx);

    // Part 1: Hibernated flag persists in SQLite `sessions.hibernated` across restart,
    // and the Hibernated card's Close Tab button honors `confirm_before_close_tab`.
    let persist_dir = TempDir::new().expect("persist data dir");

    let (ws_id, chat_a_id) = {
        let bridge =
            AppRuntime::open_at(persist_dir.path().to_path_buf()).expect("open persistent db");

        let (view, visual_cx) = mount_main_view(bridge, cx);

        let store = view.read_with(visual_cx, |v, _| v.state().clone());

        let (ws, chat_a) = store.update(visual_cx, |s, cx| {
            let ws = s
                .add_workspace(
                    "/tmp/niumadev-hib-persist".to_string(),
                    Some("PersistWs".to_string()),
                    cx,
                )
                .expect("add workspace");

            let chat_a = s
                .create_chat(Some(ws.id.clone()), None, Some("Sleeping".to_string()), cx)
                .expect("create chat a");

            let chat_b = s
                .create_chat(Some(ws.id.clone()), None, Some("Awake".to_string()), cx)
                .expect("create chat b");

            s.ensure_chat_persisted(&chat_a.chat_id);
            s.ensure_chat_persisted(&chat_b.chat_id);

            s.select_chat(&chat_a.chat_id, cx);
            s.hibernate_chat(&chat_a.chat_id, cx);

            (ws, chat_a)
        });

        visual_cx.run_until_parked();

        assert!(visual_cx.debug_bounds("hibernated-chat-card").is_some());
        assert!(visual_cx.debug_bounds("hibernated-resume-btn").is_some());
        assert!(visual_cx.debug_bounds("hibernated-close-btn").is_some());

        store
            .read_with(visual_cx, |s, _| s.runtime().clone())
            .flush_db()
            .await;

        (ws.id, chat_a.chat_id)
    };

    // Reopen from the same SQLite directory to simulate an app restart.
    {
        let reopened =
            AppRuntime::open_at(persist_dir.path().to_path_buf()).expect("reopen persistent db");

        let (view, visual_cx) = mount_main_view(reopened, cx);

        let (store, overlays) =
            view.read_with(visual_cx, |v, _| (v.state().clone(), v.overlays().clone()));

        store.read_with(visual_cx, |s, _| {
            let active = s.active_chat().expect("restored active chat");

            assert_eq!(active.chat_id, chat_a_id);
            assert!(
                active.hibernated,
                "hibernated flag must survive restart via sessions table"
            );
            assert!(!s.background_views().contains(&chat_a_id));
        });

        assert!(
            visual_cx.debug_bounds("hibernated-chat-card").is_some(),
            "reopened hibernated chat must render hibernated card"
        );

        // Close Tab button respects confirm_before_close_tab.
        store.update(visual_cx, |s, cx| {
            s.set_confirm_before_close_tab(true, cx);
        });

        visual_cx.run_until_parked();

        click_debug(visual_cx, "hibernated-close-btn");

        assert!(overlays.read_with(visual_cx, |o, _| o.is_confirm_open()));

        click_debug(visual_cx, "confirm-ok:confirm-close-chat");

        let close_bridge = store.read_with(visual_cx, |s, _| {
            assert!(!s.chats().iter().any(|c| c.chat_id == chat_a_id));

            s.runtime().clone()
        });

        let history = close_bridge
            .list_workspace_chat_history(&ws_id)
            .await
            .expect("history records");

        let closed = history
            .iter()
            .find(|r| r.chat_id == chat_a_id)
            .expect("closed chat preserved in history");

        assert_eq!(closed.lifecycle, ChatLifecycle::Closed);
        assert!(!closed.hibernated);
    }

    // Part 2: Resuming immediately loads persisted messages, kicks off background harness startup
    // without a resuming spinner, and sending while starting shows `Starting` while reusing the
    // single in-flight harness startup.
    struct PausedWarmClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        startup_barrier: Option<Arc<Notify>>,
        paused_in_init: Option<Arc<AtomicBool>>,
    }

    impl TestAgentClient for PausedWarmClient {
        fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
            let startup_barrier = self.startup_barrier.clone();
            let paused_in_init = self.paused_in_init.clone();

            Box::pin(async move {
                if let Some(entered) = paused_in_init {
                    entered.store(true, Ordering::SeqCst);
                }

                if let Some(notify) = startup_barrier {
                    notify.notified().await;
                }

                Ok(InitializeOutcome {
                    capabilities: ClientCapabilities {
                        supports_resume: true,
                        ..ClientCapabilities::default()
                    },
                    agent_name: Some("Warm Test".to_string()),
                    agent_version: Some("1.0".to_string()),
                })
            })
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let events_tx = self.events_tx.clone();

            Box::pin(async move {
                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("Echo: {}", submission.text),
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    let data_dir = TempDir::new().expect("warm data dir");
    let ws_dir = TempDir::new().expect("warm ws dir");
    let spawn_count = Arc::new(AtomicUsize::new(0));
    let pause_next = Arc::new(AtomicBool::new(false));
    let startup_barrier = Arc::new(Notify::new());
    let paused_in_init = Arc::new(AtomicBool::new(false));
    let spawn_count_for_factory = Arc::clone(&spawn_count);
    let pause_next_for_factory = Arc::clone(&pause_next);
    let barrier_for_factory = Arc::clone(&startup_barrier);
    let paused_for_factory = Arc::clone(&paused_in_init);

    let factory = simple_client_factory(move |events_tx| {
        spawn_count_for_factory.fetch_add(1, Ordering::SeqCst);

        let should_pause = pause_next_for_factory.load(Ordering::SeqCst);

        PausedWarmClient {
            events_tx,
            startup_barrier: should_pause.then(|| Arc::clone(&barrier_for_factory)),
            paused_in_init: should_pause.then(|| Arc::clone(&paused_for_factory)),
        }
    });

    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("warm bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let runtime = bridge.chat_runtime().expect("runtime started");
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            ws_dir.path().to_string_lossy().to_string(),
            Some("WarmWs".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(ws.id.clone()),
            Some(ProviderId::from("codex")),
            Some("Warm Resume".to_string()),
            cx,
        )
        .expect("create chat")
    });

    visual_cx.run_until_parked();

    // Complete turn 1 so we have persisted messages to verify upon resume.
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("First turn before sleep", window, cx);
        composer.submit_current(window, cx);
    });

    wait_until(visual_cx, 120, 10, |visual_cx| {
        view.read_with(visual_cx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .active_chat_view()
                .is_some_and(|pane| pane.read(cx).items().len() >= 2)
        })
    })
    .await;

    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

    // Hibernate and verify ActiveChat is evicted from ChatRuntime memory.
    store.update(visual_cx, |s, cx| {
        s.hibernate_chat(&chat.chat_id, cx);
    });

    wait_until(visual_cx, 80, 10, |_visual_cx| {
        runtime.get_active_chat(&chat.chat_id).is_none()
    })
    .await;

    assert!(
        runtime.get_active_chat(&chat.chat_id).is_none(),
        "hibernating must evict ActiveChat from ChatRuntime"
    );
    assert!(visual_cx.debug_bounds("hibernated-chat-card").is_some());

    // Pause the next harness spawn so we can observe immediate message hydration and
    // concurrent prompt submission while background warm-up is still in flight.
    pause_next.store(true, Ordering::SeqCst);

    click_debug(visual_cx, "hibernated-resume-btn");

    // Immediately after clicking Resume (while harness initialize is still blocked):
    // 1. Hibernated card is gone (no resuming spinner).
    // 2. Persisted turn 1 messages are already loaded in ChatView.
    assert!(visual_cx.debug_bounds("hibernated-chat-card").is_none());

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| {
                v.workspace_view()
                    .read(cx)
                    .active_chat_view()
                    .is_some_and(|pane| pane.read(cx).items().len() >= 2)
            })
        })
        .await,
        "resumed chat must load persisted messages from SQLite while harness warms up"
    );

    let loaded_count = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("chat view mounted immediately")
            .read(cx)
            .items()
            .len()
    });

    assert!(
        loaded_count >= 2,
        "resumed chat must immediately load persisted messages, got {loaded_count}"
    );

    // Wait for background warm-up to enter initialize().
    wait_until(visual_cx, 80, 10, |_visual_cx| {
        paused_in_init.load(Ordering::SeqCst)
    })
    .await;

    assert!(
        paused_in_init.load(Ordering::SeqCst),
        "resuming must start the harness in the background"
    );
    assert_eq!(spawn_count.load(Ordering::SeqCst), 2);

    // Send a prompt while background warm-up is still blocked -> shows Starting just like a new tab.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Second turn while warming", window, cx);
        composer.submit_current(window, cx);
    });

    visual_cx.run_until_parked();

    let phase_while_starting =
        store.read_with(visual_cx, |s, _| s.active_chat().map(|entry| entry.phase));

    assert_eq!(
        phase_while_starting,
        Some(ChatPhase::Starting),
        "sending while resumed harness is still starting must enter Starting phase"
    );

    // Release the background startup barrier -> turn 2 finishes using the SAME warmed harness.
    startup_barrier.notify_waiters();

    wait_until(visual_cx, 120, 10, |visual_cx| {
        view.read_with(visual_cx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .active_chat_view()
                .is_some_and(|pane| pane.read(cx).items().len() >= 4)
        })
    })
    .await;

    assert_eq!(
        spawn_count.load(Ordering::SeqCst),
        2,
        "sending while background warm-up is in flight must reuse the single starting harness"
    );

    let final_items = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat view")
            .read(cx)
            .items()
            .len()
    });

    assert!(
        final_items >= 4,
        "turn 2 must complete after background harness finishes starting, got {final_items}"
    );
}

#[gpui::test]
async fn workspace_trust_modal_switches_file_tabs_copies_full_preview_and_shows_digests(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("trust tabs data dir");
    let project_dir = TempDir::new().expect("trust tabs project dir");

    let long_hook_body = format!(
        "{{\n  \"hooks\": {{\n    \"PreToolUse\": [\n      \"{}\"\n    ]\n  }}\n}}",
        "echo-verify-full-16kb-preview-".repeat(20)
    );

    assert!(long_hook_body.len() > 500);

    fs::write(
        project_dir.path().join(".mcp.json"),
        r#"{"mcpServers":{"demo":{"command":"echo","args":["hi"]}}}"#,
    )
    .expect("write .mcp.json");

    fs::create_dir_all(project_dir.path().join(".claude")).expect("mkdir .claude");

    fs::write(
        project_dir.path().join(".claude/settings.json"),
        &long_hook_body,
    )
    .expect("write .claude/settings.json");

    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open bridge");

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            project_dir.path().to_string_lossy().to_string(),
            Some("MultiScriptRepo".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    store.update(visual_cx, |s, cx| {
        s.create_chat(Some(ws.id), None, Some("Trust Tabs".to_string()), cx)
            .expect("create chat");
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Inspect scripts", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| vcx
            .debug_bounds("trust-file-tab:0")
            .is_some())
        .await,
        "workspace trust modal script tabs should render once background scan completes"
    );

    let tab_0 = visual_cx
        .debug_bounds("trust-file-tab:0")
        .expect("first script file tab");

    let tab_1 = visual_cx
        .debug_bounds("trust-file-tab:1")
        .expect("second script file tab");

    assert!(tab_0.origin.x < tab_1.origin.x);
    assert!(visual_cx.debug_bounds("trust-file-sha256").is_some());
    assert!(visual_cx.debug_bounds("trust-bundle-hash").is_some());
    assert!(visual_cx.debug_bounds("trust-file-preview").is_some());

    // Copy both tabs and confirm neither file is truncated to 320 chars.
    click_debug(visual_cx, "trust-copy-file-btn");

    let copied_first = visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap_or_default();

    visual_cx.simulate_click(tab_1.center(), Modifiers::none());
    visual_cx.run_until_parked();

    click_debug(visual_cx, "trust-copy-file-btn");

    let copied_second = visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap_or_default();

    assert!(
        copied_first == long_hook_body || copied_second == long_hook_body,
        "full script content over 320 chars must be preserved and copyable"
    );
    assert_ne!(copied_first, copied_second);
}

#[gpui::test]
async fn window_bounds_close_guard_and_dont_ask_again_roundtrip(cx: &mut TestAppContext) {
    init_test_app(cx);

    // 1. Window bounds resolution clamps minimums, preserves maximized state, and rejects off-screen rects.
    let display = Bounds::new(point(px(0.0), px(0.0)), size(px(1920.0), px(1080.0)));
    let fallback = Bounds::new(point(px(370.0), px(160.0)), size(px(1180.0), px(760.0)));

    let restored = resolve_window_bounds(
        Some(PersistedWindowBounds {
            x: 120,
            y: 80,
            width: 1400,
            height: 900,
            maximized: true,
        }),
        &[display],
        fallback,
    );

    assert_eq!(
        restored,
        WindowBounds::Maximized(Bounds::new(
            point(px(120.0), px(80.0)),
            size(px(1400.0), px(900.0)),
        ))
    );

    let clamped = resolve_window_bounds(
        Some(PersistedWindowBounds {
            x: 40,
            y: 40,
            width: 300,
            height: 200,
            maximized: false,
        }),
        &[display],
        fallback,
    );

    assert_eq!(
        clamped,
        WindowBounds::Windowed(Bounds::new(
            point(px(40.0), px(40.0)),
            size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT)),
        ))
    );

    let offscreen = resolve_window_bounds(
        Some(PersistedWindowBounds {
            x: 4200,
            y: 120,
            width: 1200,
            height: 800,
            maximized: false,
        }),
        &[display],
        fallback,
    );

    assert_eq!(offscreen, WindowBounds::Windowed(fallback));

    // 2. Persistent window bounds, "Don't ask again", and window close guard.
    let temp_dir = TempDir::new().expect("sys integration data dir");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays) =
        view.read_with(visual_cx, |v, _| (v.state().clone(), v.overlays().clone()));

    let saved = PersistedWindowBounds {
        x: 160,
        y: 90,
        width: 1320,
        height: 840,
        maximized: false,
    };

    store.update(visual_cx, |s, _| {
        s.set_window_bounds(saved);
    });

    store
        .read_with(visual_cx, |s, _| s.runtime().clone())
        .flush_db()
        .await;

    let reopened = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("reopen bridge");

    assert_eq!(reopened.load_saved_window_bounds(), Some(saved));

    let chat = store.update(visual_cx, |s, cx| {
        let ws = s
            .add_workspace(
                "/tmp/niumadev-close-guard".to_string(),
                Some("GuardWs".to_string()),
                cx,
            )
            .expect("add workspace");

        s.create_chat(Some(ws.id), None, Some("Guarded".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    // Busy chat blocks window close/quit with a Warning confirm dialog and no "Don't ask again" checkbox.
    store.update(visual_cx, |s, cx| {
        s.update_chat_phase(&chat.chat_id, ChatPhase::Prompting, cx);
    });

    visual_cx.run_until_parked();

    view.update_in(visual_cx, |main_view, window, cx| {
        main_view.request_window_close(true, window, cx);
    });

    visual_cx.run_until_parked();

    assert!(overlays.read_with(visual_cx, |o, _| o.is_confirm_open()));
    assert!(
        visual_cx
            .debug_bounds("confirm-tone-icon:confirm-close-window")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("confirm-checkbox:confirm-close-window")
            .is_none(),
        "busy close-window prompt must not offer Don't ask again"
    );

    click_debug(visual_cx, "confirm-cancel:confirm-close-window");

    // Idle chat with confirm_before_close_window enabled offers "Don't ask again".
    store.update(visual_cx, |s, cx| {
        s.update_chat_phase(&chat.chat_id, ChatPhase::Ready, cx);
        s.set_confirm_before_close_window(true, cx);
    });

    visual_cx.run_until_parked();

    view.update_in(visual_cx, |main_view, window, cx| {
        main_view.request_window_close(false, window, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("confirm-checkbox:confirm-close-window")
            .is_some(),
        "idle close-window prompt must offer Don't ask again"
    );

    click_debug(visual_cx, "confirm-cancel:confirm-close-window");

    // Close Tab with "Don't ask again" checked disables confirm_before_close_tab upon confirmation.
    store.update(visual_cx, |s, cx| {
        s.set_confirm_before_close_tab(true, cx);
    });

    visual_cx.run_until_parked();

    overlays.update(visual_cx, |o, cx| {
        o.confirm_close_chat(chat.chat_id.clone(), "Guarded".to_string(), false, cx);
    });

    visual_cx.run_until_parked();

    click_debug(visual_cx, "confirm-checkbox:confirm-close-chat");

    click_debug(visual_cx, "confirm-ok:confirm-close-chat");

    store.read_with(visual_cx, |s, _| {
        assert!(s.chats().is_empty());
        assert!(
            !s.preferences().confirm_before_close_tab,
            "checking Don't ask again on Close Tab must disable future tab close prompts"
        );
    });
}

#[gpui::test]
async fn system_locale_detection_and_three_way_selector_roundtrip(cx: &mut TestAppContext) {
    init_test_app(cx);

    assert_eq!(parse_locale_tag("zh-CN"), ResolvedLocale::ZhCn);
    assert_eq!(parse_locale_tag("zh_Hans_CN.UTF-8"), ResolvedLocale::ZhCn);
    assert_eq!(parse_locale_tag("zh-TW"), ResolvedLocale::ZhCn);
    assert_eq!(parse_locale_tag("zh"), ResolvedLocale::ZhCn);
    assert_eq!(parse_locale_tag("en-US"), ResolvedLocale::En);
    assert_eq!(parse_locale_tag("en_GB.UTF-8"), ResolvedLocale::En);
    assert_eq!(parse_locale_tag("ja-JP"), ResolvedLocale::En);
    assert_eq!(parse_locale_tag(""), ResolvedLocale::En);

    let _os_locale = detect_os_system_locale();

    let temp_dir = TempDir::new().expect("system locale data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open bridge");

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    store.update(visual_cx, |s, cx| {
        s.set_system_locale_for_test(ResolvedLocale::ZhCn, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|_window, cx| cx.ui_locale()),
        ResolvedLocale::ZhCn
    );

    store.update(visual_cx, |s, cx| {
        s.set_locale_preference(LocalePreference::En, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|_window, cx| cx.ui_locale()),
        ResolvedLocale::En
    );

    store.update(visual_cx, |s, cx| {
        s.set_locale_preference(LocalePreference::System, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|_window, cx| cx.ui_locale()),
        ResolvedLocale::ZhCn
    );
}

#[gpui::test]
async fn shortcut_recording_pauses_global_hotkeys_and_captures_existing_chords(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let temp_dir = TempDir::new().expect("shortcut recording data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open bridge");

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays, settings_dialog) = view.read_with(visual_cx, |v, _| {
        (
            v.state().clone(),
            v.overlays().clone(),
            v.settings_dialog().clone(),
        )
    });

    overlays.update(visual_cx, |o, cx| {
        o.open_settings(cx);
    });

    settings_dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Shortcuts, cx);
    });

    visual_cx.run_until_parked();

    let shortcuts_panel =
        settings_dialog.read_with(visual_cx, |d, _| d.shortcuts_panel_for_test().clone());

    let dispatch_chord = |visual_cx: &mut VisualTestContext, spec: &str| {
        visual_cx.update(|window, cx| {
            let keystroke =
                Keystroke::parse_with_os(spec, cx.platform_info().os).expect("parse keystroke");

            window.dispatch_keystroke(keystroke, cx);
        });

        visual_cx.run_until_parked();
    };

    assert!(store.read_with(visual_cx, |s, _| s.sidebar_open()));
    assert!(!visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));

    // 1. Pressing existing ToggleSidebar chord (secondary-b) while recording nav.quickSearch
    // records the chord instead of toggling the sidebar.
    settings_dialog.update(visual_cx, |d, cx| {
        d.scroll_to_offset_y_for_test(px(260.0), cx);
    });

    visual_cx.run_until_parked();

    click_debug(visual_cx, "shortcut-record:nav.quickSearch");

    assert_eq!(
        shortcuts_panel.read_with(visual_cx, |p, _| p.recording_action_for_test()),
        Some(ACTION_NAV_QUICK_SEARCH)
    );
    assert!(visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));

    dispatch_chord(visual_cx, "secondary-b");

    assert!(
        store.read_with(visual_cx, |s, _| s.sidebar_open()),
        "recording secondary-b must not trigger ToggleSidebar"
    );
    assert_eq!(
        shortcuts_panel.read_with(visual_cx, |p, _| p.recording_action_for_test()),
        None
    );
    assert!(!visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));
    assert_eq!(
        store.read_with(visual_cx, |s, _| {
            s.preferences()
                .keybindings
                .get(ACTION_NAV_QUICK_SEARCH)
                .cloned()
                .flatten()
        }),
        Some("secondary-b".to_string())
    );

    // 2. Pressing OpenSettings chord (secondary-,) while recording workspace.add
    // records the chord without dismissing the Settings dialog.
    click_debug(visual_cx, "shortcut-record:workspace.add");

    assert_eq!(
        shortcuts_panel.read_with(visual_cx, |p, _| p.recording_action_for_test()),
        Some(ACTION_WORKSPACE_ADD)
    );
    assert!(visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));

    dispatch_chord(visual_cx, "secondary-,");

    assert!(
        overlays.read_with(visual_cx, |o, _| o.is_settings_open()),
        "recording secondary-, must not close the Settings dialog"
    );
    assert_eq!(
        store.read_with(visual_cx, |s, _| {
            s.preferences()
                .keybindings
                .get(ACTION_WORKSPACE_ADD)
                .cloned()
                .flatten()
        }),
        Some("secondary-,".to_string())
    );
    assert!(!visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));

    // 3. Pressing Escape intercepts and cancels recording before Settings closes, resuming hotkeys.
    settings_dialog.update(visual_cx, |d, cx| {
        d.scroll_to_offset_y_for_test(px(0.0), cx);
    });

    visual_cx.run_until_parked();

    click_debug(visual_cx, "shortcut-record:chat.new");

    assert!(visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(overlays.read_with(visual_cx, |o, _| o.is_settings_open()));
    assert_eq!(
        shortcuts_panel.read_with(visual_cx, |p, _| p.recording_action_for_test()),
        None
    );
    assert!(!visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));

    // 4. Switching away from Shortcuts while recording stops recording and restores global hotkeys.
    click_debug(visual_cx, "shortcut-record:chat.new");

    assert!(visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));

    click_debug(visual_cx, "settings-nav-item:General");

    assert_eq!(
        shortcuts_panel.read_with(visual_cx, |p, _| p.recording_action_for_test()),
        None
    );
    assert!(!visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));

    // 5. After resetting bindings, global hotkeys fire normally again.
    store.update(visual_cx, |s, cx| {
        s.reset_all_keybindings(cx);
    });

    visual_cx.run_until_parked();

    dispatch_chord(visual_cx, "secondary-b");

    assert!(
        !store.read_with(visual_cx, |s, _| s.sidebar_open()),
        "global ToggleSidebar shortcut must resume working after recording stops"
    );
}

fn build_mock_update_zip(exe_bytes: &[u8]) -> Vec<u8> {
    #[cfg(windows)]
    {
        let dir = TempDir::new().expect("temp zip dir");
        let zip_path = dir.path().join("mock-release.zip");
        let file = File::create(&zip_path).expect("create zip");

        let mut writer = ZipWriter::new(file);

        writer
            .start_file(WINDOWS_EXECUTABLE_NAME, SimpleFileOptions::default())
            .expect("start zip entry");

        writer.write_all(exe_bytes).expect("write exe bytes");
        writer.finish().expect("finish zip");

        fs::read(&zip_path).expect("read zip bytes")
    }

    #[cfg(not(windows))]
    {
        exe_bytes.to_vec()
    }
}

fn spawn_mock_update_feed_server(
    version: &str,
    zip_bytes: Vec<u8>,
    cx: &mut VisualTestContext,
) -> String {
    let sha256 = hex::encode(Sha256::digest(&zip_bytes));
    let version = version.to_string();

    let (tx, rx) = std_mpsc::channel::<String>();

    cx.update(|_w, app| {
        Tokio::spawn(app, async move {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock update server");

            let addr = listener.local_addr().expect("local addr");
            let base_url = format!("http://{addr}");

            let manifest = format!(
                r#"{{
                    "version": "{version}",
                    "tag": "v{version}",
                    "releaseDate": "2026-05-01T12:00:00Z",
                    "releaseNotes": "Highlights:\n- Faster startup\n- Auto-update flow",
                    "targets": {{
                        "windows-x86_64": {{
                            "url": "{base_url}/NiuMaDev-{version}.zip",
                            "sha256": "{sha256}",
                            "size": {}
                        }}
                    }}
                }}"#,
                zip_bytes.len()
            );

            let _ = tx.send(base_url);

            for _ in 0..10 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };

                let manifest_body = manifest.clone();
                let payload = zip_bytes.clone();
                let zip_route = format!("/NiuMaDev-{version}.zip");

                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];

                    let Ok(read) = stream.read(&mut buf).await else {
                        return;
                    };

                    let req = String::from_utf8_lossy(&buf[..read]);

                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");

                    if path == "/v3/stable.json" || path == "/v3/nightly.json" {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            manifest_body.len()
                        );

                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(manifest_body.as_bytes()).await;
                    } else if path == zip_route {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );

                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(&payload).await;
                    } else {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }

                    let _ = stream.shutdown().await;
                });
            }
        })
        .detach();
    });

    rx.recv_timeout(Duration::from_secs(5))
        .expect("mock update server URL")
}

struct DynamicMockUpdateFeedState {
    manifest_version: Option<String>,
    releases: BTreeMap<String, Vec<u8>>,
    manifest_requests: usize,
    download_requests: Vec<String>,
}

fn spawn_dynamic_mock_update_feed_server(
    initial_version: &str,
    releases: Vec<(&str, Vec<u8>)>,
    cx: &mut VisualTestContext,
) -> (String, Arc<Mutex<DynamicMockUpdateFeedState>>) {
    let release_map = releases
        .into_iter()
        .map(|(version, bytes)| (version.to_string(), bytes))
        .collect::<BTreeMap<_, _>>();

    let state = Arc::new(Mutex::new(DynamicMockUpdateFeedState {
        manifest_version: Some(initial_version.to_string()),
        releases: release_map,
        manifest_requests: 0,
        download_requests: Vec::new(),
    }));

    let server_state = Arc::clone(&state);
    let (tx, rx) = std_mpsc::channel::<String>();

    cx.update(|_w, app| {
        Tokio::spawn(app, async move {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind dynamic mock update server");

            let addr = listener.local_addr().expect("local addr");
            let base_url = format!("http://{addr}");

            let _ = tx.send(base_url.clone());

            for _ in 0..64 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };

                let base_url = base_url.clone();
                let server_state = Arc::clone(&server_state);

                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];

                    let Ok(read) = stream.read(&mut buf).await else {
                        return;
                    };

                    let req = String::from_utf8_lossy(&buf[..read]);

                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");

                    if path == "/v3/stable.json" || path == "/v3/nightly.json" {
                        let manifest_body = {
                            let mut guard = server_state.lock();

                            guard.manifest_requests += 1;

                            guard.manifest_version.clone().map(|version| {
                                let payload = guard
                                    .releases
                                    .get(&version)
                                    .cloned()
                                    .unwrap_or_else(|| build_mock_update_zip(b"placeholder"));

                                let sha256 = hex::encode(Sha256::digest(&payload));

                                format!(
                                    r#"{{
                                        "version": "{version}",
                                        "tag": "v{version}",
                                        "releaseDate": "2026-05-01T12:00:00Z",
                                        "releaseNotes": "Release {version}",
                                        "targets": {{
                                            "windows-x86_64": {{
                                                "url": "{base_url}/NiuMaDev-{version}.zip",
                                                "sha256": "{sha256}",
                                                "size": {}
                                            }}
                                        }}
                                    }}"#,
                                    payload.len()
                                )
                            })
                        };

                        if let Some(body) = manifest_body {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );

                            let _ = stream.write_all(header.as_bytes()).await;
                            let _ = stream.write_all(body.as_bytes()).await;
                        } else {
                            let _ = stream
                                .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                    } else if let Some(version) = path
                        .strip_prefix("/NiuMaDev-")
                        .and_then(|rest| rest.strip_suffix(".zip"))
                    {
                        let payload = {
                            let mut guard = server_state.lock();

                            guard.download_requests.push(path.to_string());

                            guard.releases.get(version).cloned()
                        };

                        if let Some(payload) = payload {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len()
                            );

                            let _ = stream.write_all(header.as_bytes()).await;
                            let _ = stream.write_all(&payload).await;
                        } else {
                            let _ = stream
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                    } else {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }

                    let _ = stream.shutdown().await;
                });
            }
        })
        .detach();
    });

    let base_url = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("dynamic mock update server URL");

    (base_url, state)
}

#[gpui::test]
async fn settings_about_renders_actions_and_persists_update_preferences(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let data_path = temp_dir.path().to_path_buf();
    let bridge = AppRuntime::open_at(data_path.clone()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays) = view.read_with(visual_cx, |main_view, _| {
        (main_view.state().clone(), main_view.overlays().clone())
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });

    visual_cx.run_until_parked();

    click_debug(visual_cx, "settings-nav-item:About");

    assert!(visual_cx.debug_bounds("settings-about-panel").is_some());
    assert!(visual_cx.debug_bounds("settings-about-identity").is_some());
    assert!(visual_cx.debug_bounds("about-copy-system-info").is_none());
    assert!(visual_cx.debug_bounds("about-open-data-dir").is_none());

    overlays.update(visual_cx, |overlays, cx| {
        overlays.push_toast(nmd_ui::ToastTone::Success, "Saved", None, cx);
    });

    visual_cx.run_until_parked();

    let toast_bounds = visual_cx
        .debug_bounds("toast-viewport")
        .expect("pushing a toast should display the toast viewport");

    assert!(
        f32::from(toast_bounds.origin.x) > 500.0,
        "toast viewport should anchor on the right side, got {toast_bounds:?}"
    );
    assert!(
        f32::from(toast_bounds.origin.y) >= TITLEBAR_HEIGHT
            && f32::from(toast_bounds.origin.y) < TITLEBAR_HEIGHT + 40.0,
        "toast viewport should anchor at top-right below the titlebar, got {toast_bounds:?}"
    );

    store.update(visual_cx, |store, cx| {
        store.set_auto_check_updates(false, cx);
        store.set_update_channel(UpdateChannel::Nightly, cx);
    });

    visual_cx.run_until_parked();

    store
        .read_with(visual_cx, |s, _| s.runtime().clone())
        .flush_db()
        .await;

    let reopened = AppRuntime::open_at(data_path).expect("reopen bridge");
    let hydrated = reopened.hydrate_initial_state().expect("hydrate state");

    assert!(!hydrated.persisted_app_state.preferences.auto_check_updates);
    assert_eq!(
        hydrated.persisted_app_state.preferences.update_channel,
        UpdateChannel::Nightly
    );
}

#[gpui::test]
async fn updater_mock_flow_downloads_waits_for_busy_chat_and_installs_when_idle(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let install_dir = temp_dir.path().join("install");
    let updates_dir = temp_dir.path().join("updates");
    let workspace_dir = temp_dir.path().join("workspace");

    #[cfg(windows)]
    let mock_binary_name = WINDOWS_EXECUTABLE_NAME;

    #[cfg(not(windows))]
    let mock_binary_name = "NiuMaDev";

    fs::create_dir_all(&install_dir).expect("create install dir");
    fs::create_dir_all(&workspace_dir).expect("create workspace dir");
    fs::write(install_dir.join(mock_binary_name), b"old-v3-exe").expect("seed old exe");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_test_app(cx);

    let installed_archive = Arc::new(Mutex::new(None::<PathBuf>));
    let installed_capture = Arc::clone(&installed_archive);
    let staging_dir = updates_dir.join("staging");

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        let placeholder_config = UpdaterRuntimeConfig {
            feed_base_url: "http://127.0.0.1:1".to_string(),
            current_version: "3.0.0-alpha.0".to_string(),
            target_key: "windows-x86_64".to_string(),
            updates_dir: updates_dir.clone(),
            install_dir: Some(install_dir.clone()),
            use_sparkle: false,
            auto_schedule: false,
            quit_on_install: false,
            install_hook: None,
        };

        MainView::new_with_bridge_and_updater_config(
            Instant::now(),
            bridge,
            placeholder_config,
            window,
            cx,
        )
    });

    visual_cx.run_until_parked();

    let zip_bytes = build_mock_update_zip(b"updated-v3-0-1-exe");
    let feed_base_url = spawn_mock_update_feed_server("3.0.1", zip_bytes, visual_cx);

    let (store, updater) = view.read_with(visual_cx, |main_view, _| {
        (main_view.state().clone(), main_view.updater().clone())
    });

    let real_config = UpdaterRuntimeConfig {
        feed_base_url,
        current_version: "3.0.0-alpha.0".to_string(),
        target_key: "windows-x86_64".to_string(),
        updates_dir,
        install_dir: Some(install_dir.clone()),
        use_sparkle: false,
        auto_schedule: false,
        quit_on_install: false,
        install_hook: Some(Arc::new(move |archive, target_install| {
            #[cfg(windows)]
            install_zip_package(
                archive,
                &staging_dir,
                target_install,
                &APP_WINDOWS_PACKAGE_LAYOUT,
            )?;

            #[cfg(not(windows))]
            {
                let _ = &staging_dir;

                fs::copy(archive, target_install.join(mock_binary_name))
                    .map_err(|err| InstallError::Install(err.to_string()))?;
            }

            *installed_capture.lock() = Some(archive.to_path_buf());

            Ok(())
        })),
    };

    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), real_config, cx);

        controller.check_for_updates(true, cx);
    });

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;

    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.state().status),
        AppUpdateStatus::Available
    );
    assert!(visual_cx.debug_bounds("update-notification-card").is_some());

    // Create a workspace chat and mark it busy before downloading so the card offers Restart After Turn.
    let chat_id = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(workspace_dir.display().to_string(), Some("Demo".into()), cx)
            .expect("add workspace");

        let chat = store
            .create_chat(Some(ws.id), None, None, cx)
            .expect("create chat");

        store.update_chat_phase(&chat.chat_id, ChatPhase::Prompting, cx);

        chat.chat_id
    });

    visual_cx.run_until_parked();

    click_debug_no_park(visual_cx, "update-card-download");

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Downloaded
    })
    .await;

    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.state().status),
        AppUpdateStatus::Downloaded
    );

    click_debug(visual_cx, "update-card-restart-after-turn");

    assert!(updater.read_with(visual_cx, |c, _| c.waiting_for_idle()));
    assert!(visual_cx.debug_bounds("update-card-cancel-wait").is_some());
    assert!(installed_archive.lock().is_none());

    // Finishing the active chat turn automatically triggers installation.
    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&chat_id, ChatPhase::Idle, cx);
    });

    pump_until(visual_cx, |_visual_cx| installed_archive.lock().is_some()).await;

    assert!(installed_archive.lock().is_some());
    assert_eq!(
        fs::read(install_dir.join(mock_binary_name)).expect("read updated exe"),
        b"updated-v3-0-1-exe"
    );
}

#[gpui::test]
async fn updater_non_writable_install_dir_prompts_manual_download_and_can_dismiss_card(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let updates_dir = temp_dir.path().join("updates");
    let unwritable_install_dir = temp_dir.path().join("missing-readonly-install");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        let placeholder_config = UpdaterRuntimeConfig {
            feed_base_url: "http://127.0.0.1:1".to_string(),
            current_version: "3.0.0-alpha.0".to_string(),
            target_key: "windows-x86_64".to_string(),
            updates_dir: updates_dir.clone(),
            install_dir: Some(unwritable_install_dir.clone()),
            use_sparkle: false,
            auto_schedule: false,
            quit_on_install: false,
            install_hook: None,
        };

        MainView::new_with_bridge_and_updater_config(
            Instant::now(),
            bridge,
            placeholder_config,
            window,
            cx,
        )
    });

    visual_cx.run_until_parked();

    let zip_bytes = build_mock_update_zip(b"updated-exe");
    let feed_base_url = spawn_mock_update_feed_server("3.0.2", zip_bytes, visual_cx);

    let (store, overlays, updater) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.state().clone(),
            main_view.overlays().clone(),
            main_view.updater().clone(),
        )
    });

    let config = UpdaterRuntimeConfig {
        feed_base_url,
        current_version: "3.0.0-alpha.0".to_string(),
        target_key: "windows-x86_64".to_string(),
        updates_dir,
        install_dir: Some(unwritable_install_dir),
        use_sparkle: false,
        auto_schedule: false,
        quit_on_install: false,
        install_hook: None,
    };

    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), config, cx);

        controller.check_for_updates(true, cx);
    });

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;

    click_debug(visual_cx, "update-card-download");

    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.state().status),
        AppUpdateStatus::Error
    );
    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.error_type()),
        Some(UpdateErrorType::NotWritable)
    );
    assert!(
        visual_cx
            .debug_bounds("update-card-download-manually")
            .is_some(),
        "floating card should present manual download button when install dir is not writable"
    );

    // Dismissing the floating card hides the overlay while About still displays the manual-update banner.
    click_debug(visual_cx, "update-card-dismiss");

    assert!(visual_cx.debug_bounds("update-notification-card").is_none());

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });

    visual_cx.run_until_parked();

    click_debug(visual_cx, "settings-nav-item:About");

    assert!(
        visual_cx
            .debug_bounds("about-not-writable-banner")
            .is_some(),
        "About page should continue showing the read-only install folder prompt"
    );
    assert!(
        visual_cx.debug_bounds("about-download-manually").is_some(),
        "About page should provide a manual download button"
    );
    assert!(
        visual_cx.debug_bounds("about-check-updates").is_some(),
        "About page should keep showing Check for Updates button even on not-writable error"
    );
}

#[gpui::test]
async fn settings_about_always_shows_check_updates_button_across_states(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let install_dir = temp_dir.path().join("install");
    let updates_dir = temp_dir.path().join("updates");
    let workspace_dir = temp_dir.path().join("workspace");

    fs::create_dir_all(&install_dir).expect("create install dir");
    fs::create_dir_all(&workspace_dir).expect("create workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        let placeholder_config = UpdaterRuntimeConfig {
            feed_base_url: "http://127.0.0.1:1".to_string(),
            current_version: "3.0.0-alpha.0".to_string(),
            target_key: "windows-x86_64".to_string(),
            updates_dir: updates_dir.clone(),
            install_dir: Some(install_dir.clone()),
            use_sparkle: false,
            auto_schedule: false,
            quit_on_install: false,
            install_hook: None,
        };

        MainView::new_with_bridge_and_updater_config(
            Instant::now(),
            bridge,
            placeholder_config,
            window,
            cx,
        )
    });

    visual_cx.run_until_parked();

    let zip_bytes = build_mock_update_zip(b"updated-v3-0-3-exe");
    let feed_base_url = spawn_mock_update_feed_server("3.0.3", zip_bytes, visual_cx);

    let (store, overlays, updater) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.state().clone(),
            main_view.overlays().clone(),
            main_view.updater().clone(),
        )
    });

    let config = UpdaterRuntimeConfig {
        feed_base_url,
        current_version: "3.0.0-alpha.0".to_string(),
        target_key: "windows-x86_64".to_string(),
        updates_dir: updates_dir.clone(),
        install_dir: Some(install_dir.clone()),
        use_sparkle: false,
        auto_schedule: false,
        quit_on_install: false,
        install_hook: None,
    };

    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), config, cx);
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });

    visual_cx.run_until_parked();

    click_debug(visual_cx, "settings-nav-item:About");

    // Idle state shows Check for Updates.
    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.state().status),
        AppUpdateStatus::Idle
    );
    assert!(visual_cx.debug_bounds("about-check-updates").is_some());

    // Trigger check from Settings -> Available keeps Check for Updates visible alongside Download.
    click_debug_no_park(visual_cx, "about-check-updates");

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("about-check-updates").is_some());
    assert!(visual_cx.debug_bounds("about-download-update").is_some());

    // Clicking Check for Updates while Available re-runs a check and settles cleanly.
    click_debug_no_park(visual_cx, "about-check-updates");

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;

    visual_cx.run_until_parked();

    // Download update -> Downloaded (idle) keeps Check for Updates visible alongside Restart to Update.
    click_debug_no_park(visual_cx, "about-download-update");

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Downloaded
    })
    .await;

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("about-check-updates").is_some());
    assert!(visual_cx.debug_bounds("about-restart-update").is_some());

    // Downloaded with a busy chat + waiting_for_idle both keep Check for Updates visible.
    let chat_id = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(workspace_dir.display().to_string(), Some("Demo".into()), cx)
            .expect("add workspace");

        let chat = store
            .create_chat(Some(ws.id), None, None, cx)
            .expect("create chat");

        store.update_chat_phase(&chat.chat_id, ChatPhase::Prompting, cx);

        chat.chat_id
    });

    // Trigger an About panel re-render after busy count changes.
    updater.update(visual_cx, |_controller, cx| {
        cx.notify();
    });

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("about-check-updates").is_some());
    assert!(visual_cx.debug_bounds("about-restart-after-turn").is_some());

    click_debug(visual_cx, "about-restart-after-turn");

    assert!(updater.read_with(visual_cx, |c, _| c.waiting_for_idle()));
    assert!(visual_cx.debug_bounds("about-check-updates").is_some());

    // Cancel waiting_for_idle and finish the chat turn before switching to an error state.
    updater.update(visual_cx, |controller, cx| {
        controller.cancel_waiting_for_idle(cx);
    });

    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&chat_id, ChatPhase::Idle, cx);
    });

    // Generic error state keeps Check for Updates visible and clickable.
    let failing_config = UpdaterRuntimeConfig {
        feed_base_url: "http://127.0.0.1:1".to_string(),
        current_version: "3.0.0-alpha.0".to_string(),
        target_key: "windows-x86_64".to_string(),
        updates_dir,
        install_dir: Some(install_dir),
        use_sparkle: false,
        auto_schedule: false,
        quit_on_install: false,
        install_hook: None,
    };

    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), failing_config, cx);

        controller.check_for_updates(true, cx);
    });

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Error
    })
    .await;

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("about-check-updates").is_some());
}

#[gpui::test]
async fn updater_silent_background_refresh_updates_available_and_downloaded_states(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let install_dir = temp_dir.path().join("install");
    let updates_dir = temp_dir.path().join("updates");
    let workspace_dir = temp_dir.path().join("workspace");

    fs::create_dir_all(&install_dir).expect("create install dir");
    fs::create_dir_all(&workspace_dir).expect("create workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        let placeholder_config = UpdaterRuntimeConfig {
            feed_base_url: "http://127.0.0.1:1".to_string(),
            current_version: "3.0.0-alpha.0".to_string(),
            target_key: "windows-x86_64".to_string(),
            updates_dir: updates_dir.clone(),
            install_dir: Some(install_dir.clone()),
            use_sparkle: false,
            auto_schedule: false,
            quit_on_install: false,
            install_hook: None,
        };

        MainView::new_with_bridge_and_updater_config(
            Instant::now(),
            bridge,
            placeholder_config,
            window,
            cx,
        )
    });

    visual_cx.run_until_parked();

    let (feed_base_url, server_state) = spawn_dynamic_mock_update_feed_server(
        "3.0.1",
        vec![
            ("3.0.1", build_mock_update_zip(b"exe-3-0-1")),
            ("3.0.2", build_mock_update_zip(b"exe-3-0-2")),
            ("3.0.3", build_mock_update_zip(b"exe-3-0-3")),
        ],
        visual_cx,
    );

    let (store, updater) = view.read_with(visual_cx, |main_view, _| {
        (main_view.state().clone(), main_view.updater().clone())
    });

    let config = UpdaterRuntimeConfig {
        feed_base_url,
        current_version: "3.0.0-alpha.0".to_string(),
        target_key: "windows-x86_64".to_string(),
        updates_dir,
        install_dir: Some(install_dir),
        use_sparkle: false,
        auto_schedule: false,
        quit_on_install: false,
        install_hook: None,
    };

    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), config, cx);

        controller.check_for_updates(true, cx);
    });

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;

    assert_eq!(
        updater.read_with(visual_cx, |c, _| {
            c.state().release.as_ref().map(|r| r.version.clone())
        }),
        Some("3.0.1".to_string())
    );

    // Dismiss the 3.0.1 floating card; silent refresh failures must preserve Available state
    // without entering Error, changing checked_at_ms, or waking observers.
    updater.update(visual_cx, |controller, cx| {
        controller.dismiss_floating_card(cx);
    });

    assert!(!updater.read_with(visual_cx, |c, _| c.should_show_floating_card()));

    let checked_before_error = updater.read_with(visual_cx, |c, _| c.state().checked_at_ms);
    let notify_count = Arc::new(AtomicUsize::new(0));
    let notify_counter = Arc::clone(&notify_count);

    let _observer = visual_cx.update(|_w, cx| {
        cx.observe(&updater, move |_entity, _cx| {
            notify_counter.fetch_add(1, Ordering::SeqCst);
        })
    });

    server_state.lock().manifest_version = None;

    assert!(updater.read_with(visual_cx, |c, _| c.can_run_background_check_for_test()));

    updater.update(visual_cx, |controller, cx| {
        controller.trigger_background_check_for_test(cx);
    });

    pump_until(visual_cx, |_visual_cx| {
        server_state.lock().manifest_requests >= 2
    })
    .await;

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.can_run_background_check_for_test())
    })
    .await;

    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.state().status),
        AppUpdateStatus::Available
    );
    assert_eq!(
        updater.read_with(visual_cx, |c, _| {
            c.state().release.as_ref().map(|r| r.version.clone())
        }),
        Some("3.0.1".to_string())
    );
    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.state().checked_at_ms),
        checked_before_error
    );
    assert_eq!(notify_count.load(Ordering::SeqCst), 0);

    // Publishing 3.0.2 updates the cached release in-place and re-shows the floating card.
    server_state.lock().manifest_version = Some("3.0.2".to_string());

    updater.update(visual_cx, |controller, cx| {
        controller.trigger_background_check_for_test(cx);
    });

    // Silent refresh must not flash status back to Checking while the request is in flight.
    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.state().status),
        AppUpdateStatus::Available
    );

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| {
            c.state()
                .release
                .as_ref()
                .is_some_and(|r| r.version == "3.0.2")
        })
    })
    .await;

    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.state().status),
        AppUpdateStatus::Available
    );
    assert!(updater.read_with(visual_cx, |c, _| c.should_show_floating_card()));

    // A subsequent silent refresh returning the same 3.0.2 release must emit zero redraws.
    let notifies_before_noop = notify_count.load(Ordering::SeqCst);
    let requests_before_noop = server_state.lock().manifest_requests;

    updater.update(visual_cx, |controller, cx| {
        controller.trigger_background_check_for_test(cx);
    });

    pump_until(visual_cx, |_visual_cx| {
        server_state.lock().manifest_requests > requests_before_noop
    })
    .await;

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.can_run_background_check_for_test())
    })
    .await;

    assert_eq!(notify_count.load(Ordering::SeqCst), notifies_before_noop);

    // Download 3.0.2 to reach Downloaded state.
    updater.update(visual_cx, |controller, cx| {
        controller.download_update(cx);
    });

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Downloaded
    })
    .await;

    let archive_302 = updater
        .read_with(visual_cx, |c, _| c.downloaded_archive_path_for_test())
        .expect("downloaded 3.0.2 archive path");

    assert!(archive_302.is_file());

    // While waiting_for_idle is armed for a busy chat, background refresh must be suppressed.
    let chat_id = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(workspace_dir.display().to_string(), Some("Demo".into()), cx)
            .expect("add workspace");

        let chat = store
            .create_chat(Some(ws.id), None, None, cx)
            .expect("create chat");

        store.update_chat_phase(&chat.chat_id, ChatPhase::Prompting, cx);

        chat.chat_id
    });

    updater.update(visual_cx, |controller, cx| {
        controller.schedule_install_when_idle(cx);
    });

    assert!(updater.read_with(visual_cx, |c, _| c.waiting_for_idle()));
    assert!(!updater.read_with(visual_cx, |c, _| c.can_run_background_check_for_test()));

    // Once waiting_for_idle is cancelled, a newer 3.0.3 release supersedes the downloaded 3.0.2
    // package and deletes the stale archive asynchronously.
    updater.update(visual_cx, |controller, cx| {
        controller.cancel_waiting_for_idle(cx);
    });

    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&chat_id, ChatPhase::Idle, cx);
    });

    assert!(updater.read_with(visual_cx, |c, _| c.can_run_background_check_for_test()));

    server_state.lock().manifest_version = Some("3.0.3".to_string());

    updater.update(visual_cx, |controller, cx| {
        controller.trigger_background_check_for_test(cx);
    });

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| {
            c.state().status == AppUpdateStatus::Available
                && c.state()
                    .release
                    .as_ref()
                    .is_some_and(|r| r.version == "3.0.3")
        })
    })
    .await;

    assert!(
        updater
            .read_with(visual_cx, |c, _| c.downloaded_archive_path_for_test())
            .is_none()
    );

    pump_until(visual_cx, |_visual_cx| !archive_302.exists()).await;

    assert!(!archive_302.exists());
}

#[gpui::test]
async fn updater_download_refreshes_stale_manifest_and_skips_when_fresh(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let install_dir = temp_dir.path().join("install");
    let updates_dir = temp_dir.path().join("updates");

    fs::create_dir_all(&install_dir).expect("create install dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        let placeholder_config = UpdaterRuntimeConfig {
            feed_base_url: "http://127.0.0.1:1".to_string(),
            current_version: "3.0.0-alpha.0".to_string(),
            target_key: "windows-x86_64".to_string(),
            updates_dir: updates_dir.clone(),
            install_dir: Some(install_dir.clone()),
            use_sparkle: false,
            auto_schedule: false,
            quit_on_install: false,
            install_hook: None,
        };

        MainView::new_with_bridge_and_updater_config(
            Instant::now(),
            bridge,
            placeholder_config,
            window,
            cx,
        )
    });

    visual_cx.run_until_parked();

    let (feed_base_url, server_state) = spawn_dynamic_mock_update_feed_server(
        "3.0.1",
        vec![
            ("3.0.1", build_mock_update_zip(b"exe-3-0-1")),
            ("3.0.2", build_mock_update_zip(b"exe-3-0-2")),
        ],
        visual_cx,
    );

    let (store, updater) = view.read_with(visual_cx, |main_view, _| {
        (main_view.state().clone(), main_view.updater().clone())
    });

    let config = UpdaterRuntimeConfig {
        feed_base_url: feed_base_url.clone(),
        current_version: "3.0.0-alpha.0".to_string(),
        target_key: "windows-x86_64".to_string(),
        updates_dir: updates_dir.clone(),
        install_dir: Some(install_dir.clone()),
        use_sparkle: false,
        auto_schedule: false,
        quit_on_install: false,
        install_hook: None,
    };

    // Case 1: Fresh manifest (< 5 min) skips redundant manifest re-fetch before download.
    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), config.clone(), cx);

        controller.check_for_updates(true, cx);
    });

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;

    assert_eq!(server_state.lock().manifest_requests, 1);

    server_state.lock().manifest_version = Some("3.0.2".to_string());

    updater.update(visual_cx, |controller, cx| {
        controller.download_update(cx);
    });

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Downloaded
    })
    .await;

    assert_eq!(server_state.lock().manifest_requests, 1);
    assert_eq!(
        updater.read_with(visual_cx, |c, _| {
            c.state().release.as_ref().map(|r| r.version.clone())
        }),
        Some("3.0.1".to_string())
    );
    assert_eq!(
        server_state.lock().download_requests,
        vec!["/NiuMaDev-3.0.1.zip".to_string()]
    );

    // Case 2: Stale manifest (>= 5 min) refreshes first and downloads the newer 3.0.2 directly.
    {
        let mut guard = server_state.lock();

        guard.manifest_version = Some("3.0.1".to_string());

        guard.download_requests.clear();
    }

    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), config, cx);

        controller.check_for_updates(true, cx);
    });

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;

    server_state.lock().manifest_version = Some("3.0.2".to_string());

    let stale_ms = now_ms()
        .saturating_sub(u64::try_from(PRE_DOWNLOAD_REFRESH_MAX_AGE.as_millis()).unwrap_or(0))
        .saturating_sub(1_000);

    updater.update(visual_cx, |controller, cx| {
        controller.set_checked_at_ms_for_test(Some(stale_ms));
        controller.download_update(cx);
    });

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Downloaded
    })
    .await;

    assert_eq!(server_state.lock().manifest_requests, 3);
    assert_eq!(
        updater.read_with(visual_cx, |c, _| {
            c.state().release.as_ref().map(|r| r.version.clone())
        }),
        Some("3.0.2".to_string())
    );
    assert_eq!(
        server_state.lock().download_requests,
        vec!["/NiuMaDev-3.0.2.zip".to_string()]
    );
}

#[gpui::test]
async fn updater_download_precheck_falls_back_on_error_and_stops_on_retracted_release(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let install_dir = temp_dir.path().join("install");
    let updates_dir = temp_dir.path().join("updates");

    fs::create_dir_all(&install_dir).expect("create install dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        let placeholder_config = UpdaterRuntimeConfig {
            feed_base_url: "http://127.0.0.1:1".to_string(),
            current_version: "3.0.0-alpha.0".to_string(),
            target_key: "windows-x86_64".to_string(),
            updates_dir: updates_dir.clone(),
            install_dir: Some(install_dir.clone()),
            use_sparkle: false,
            auto_schedule: false,
            quit_on_install: false,
            install_hook: None,
        };

        MainView::new_with_bridge_and_updater_config(
            Instant::now(),
            bridge,
            placeholder_config,
            window,
            cx,
        )
    });

    visual_cx.run_until_parked();

    let (feed_base_url, server_state) = spawn_dynamic_mock_update_feed_server(
        "3.0.1",
        vec![("3.0.1", build_mock_update_zip(b"exe-3-0-1"))],
        visual_cx,
    );

    let (store, updater) = view.read_with(visual_cx, |main_view, _| {
        (main_view.state().clone(), main_view.updater().clone())
    });

    let config = UpdaterRuntimeConfig {
        feed_base_url,
        current_version: "3.0.0-alpha.0".to_string(),
        target_key: "windows-x86_64".to_string(),
        updates_dir,
        install_dir: Some(install_dir),
        use_sparkle: false,
        auto_schedule: false,
        quit_on_install: false,
        install_hook: None,
    };

    let stale_ms = now_ms()
        .saturating_sub(u64::try_from(PRE_DOWNLOAD_REFRESH_MAX_AGE.as_millis()).unwrap_or(0))
        .saturating_sub(1_000);

    // Case 1: Pre-download manifest check fails with HTTP 500 -> falls back to cached 3.0.1.
    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), config.clone(), cx);

        controller.check_for_updates(true, cx);
    });

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;

    server_state.lock().manifest_version = None;

    updater.update(visual_cx, |controller, cx| {
        controller.set_checked_at_ms_for_test(Some(stale_ms));
        controller.download_update(cx);
    });

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Downloaded
    })
    .await;

    assert_eq!(
        updater.read_with(visual_cx, |c, _| {
            c.state().release.as_ref().map(|r| r.version.clone())
        }),
        Some("3.0.1".to_string())
    );
    assert_eq!(
        server_state.lock().download_requests,
        vec!["/NiuMaDev-3.0.1.zip".to_string()]
    );

    // Case 2: Pre-download manifest check finds feed reverted to current version (UpToDate) ->
    // aborts download and transitions cleanly to UpToDate.
    {
        let mut guard = server_state.lock();

        guard.manifest_version = Some("3.0.1".to_string());

        guard.download_requests.clear();
    }

    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), config, cx);

        controller.check_for_updates(true, cx);
    });

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;

    server_state.lock().manifest_version = Some("3.0.0-alpha.0".to_string());

    updater.update(visual_cx, |controller, cx| {
        controller.set_checked_at_ms_for_test(Some(stale_ms));
        controller.download_update(cx);
    });

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::UpToDate
    })
    .await;

    assert!(
        updater
            .read_with(visual_cx, |c, _| c.state().release.clone())
            .is_none()
    );
    assert!(server_state.lock().download_requests.is_empty());
}

#[gpui::test]
async fn composer_isolates_draft_state_per_chat_tab_and_prunes_closed_tabs(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let (ws_id, chat_a, chat_b) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/draft-iso-repo".to_string(),
                Some("DraftIso".to_string()),
                cx,
            )
            .expect("add workspace");

        let a = store
            .create_chat(Some(ws.id.clone()), None, Some("Tab A".to_string()), cx)
            .expect("create chat A");

        let b = store
            .create_chat(Some(ws.id.clone()), None, Some("Tab B".to_string()), cx)
            .expect("create chat B");

        store.select_chat(&a.chat_id, cx);

        (ws.id, a, b)
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    // Populate Tab A with text, an image attachment, and a file reference.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Unsent draft for Tab A", window, cx);
        composer.attach_image_for_test(TINY_PNG.to_vec(), "image/png", cx);

        composer.add_file_reference(
            FileReference {
                relative_path: "src/main.rs".to_string(),
                absolute_path: "/tmp/draft-iso-repo/src/main.rs".to_string(),
                reference_type: FileReferenceType::File,
            },
            Some(window),
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Unsent draft for Tab A"
    );
    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 1);
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.references().len()),
        1
    );

    // Switching to Tab B must clear the visible composer instead of leaking Tab A's draft.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(composer.read_with(visual_cx, |c, cx| c.draft_text(cx)), "");
    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 0);
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.references().len()),
        0
    );

    // Type an independent draft in Tab B and switch back to Tab A.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Tab B work in progress", window, cx);
    });

    visual_cx.run_until_parked();

    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_a.chat_id, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Unsent draft for Tab A"
    );
    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 1);
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.references().len()),
        1
    );

    // Switching back to Tab B restores Tab B's draft without attachments from Tab A.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Tab B work in progress"
    );
    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 0);
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.references().len()),
        0
    );

    // Hibernating and resuming Tab B preserves its unsent draft.
    store.update(visual_cx, |store, cx| {
        store.hibernate_chat(&chat_b.chat_id, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(composer.read_with(visual_cx, |c, cx| c.draft_text(cx)), "");

    store.update(visual_cx, |store, cx| {
        store.resume_chat(&chat_b.chat_id, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Tab B work in progress"
    );

    // Creating a new tab starts empty while keeping Tab B's draft saved.
    let chat_c = store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws_id), None, Some("Tab C".to_string()), cx)
            .expect("create chat C")
    });

    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_c.chat_id)
    );
    assert_eq!(composer.read_with(visual_cx, |c, cx| c.draft_text(cx)), "");

    // Closing background Tab A immediately prunes its saved draft while keeping Tab B's draft.
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.saved_draft_count()),
        2
    );

    store.update(visual_cx, |store, cx| {
        store
            .close_chat_tab(&chat_a.chat_id, cx)
            .expect("close tab A");
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.saved_draft_count()),
        1
    );

    // Closing Tab B as well leaves no stale saved drafts.
    store.update(visual_cx, |store, cx| {
        store
            .close_chat_tab(&chat_b.chat_id, cx)
            .expect("close tab B");
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.saved_draft_count()),
        0
    );
}

#[gpui::test]
async fn composer_focuses_on_chat_click_and_tab_switch(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let (chat_a, chat_b) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/focus-flow-repo".to_string(),
                Some("FocusFlow".to_string()),
                cx,
            )
            .expect("add workspace");

        let a = store
            .create_chat(Some(ws.id.clone()), None, Some("Tab A".to_string()), cx)
            .expect("create chat A");

        let b = store
            .create_chat(Some(ws.id), None, Some("Tab B".to_string()), cx)
            .expect("create chat B");

        (a, b)
    });

    visual_cx.run_until_parked();

    let composer_handle = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_focus_handle(cx)
    });

    let root_handle = view.read_with(visual_cx, |v, cx| v.focus_handle(cx));

    // 1. Creating and activating Tab B must focus the composer input.
    assert!(
        visual_cx.update(|window, _| composer_handle.is_focused(window)),
        "activating a new chat tab must focus the composer input"
    );

    // 2. Move focus away, then click inside empty chat content area -> focus returns to composer.
    visual_cx.update(|window, cx| {
        window.focus(&root_handle, cx);
    });

    visual_cx.run_until_parked();

    assert!(!visual_cx.update(|window, _| composer_handle.is_focused(window)));

    let viewport = visual_cx.update(|window, _| window.viewport_size());
    let chat_center = point(viewport.width * 0.65, viewport.height * 0.35);

    visual_cx.simulate_click(chat_center, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|window, _| composer_handle.is_focused(window)),
        "clicking inside an empty chat view must focus the composer input"
    );

    // 3. Move focus away, then switch tabs to Tab A -> composer input receives focus.
    visual_cx.update(|window, cx| {
        window.focus(&root_handle, cx);
    });

    visual_cx.run_until_parked();

    assert!(!visual_cx.update(|window, _| composer_handle.is_focused(window)));

    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_a.chat_id, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|window, _| composer_handle.is_focused(window)),
        "switching to another chat tab must focus the composer input"
    );

    // 4. Populate Tab A with transcript rows, drag-select text (ChatView keeps focus for Cmd/Ctrl+C),
    //    then single-click anywhere in the transcript -> focus returns to composer input.
    let chat_view = view
        .read_with(visual_cx, |v, cx| {
            v.workspace_view().read(cx).active_chat_view()
        })
        .expect("active chat view");

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_a.chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("focus-u1"),
                        turn: 1,
                        text: "Check focus behavior".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1_750_000_000_000,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("focus-a1"),
                        turn: 1,
                        text: "Selectable reply line for verifying click focus.".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: false,
                        created_at_ms: 1_750_000_001_000,
                    })),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Tab A".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let reply_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 0))
        .expect("reply segment bounds");

    let drag_start = point(reply_bounds.left() + px(2.0), reply_bounds.center().y);
    let drag_end = point(reply_bounds.right() - px(2.0), reply_bounds.center().y);

    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let chat_focus_handle = chat_view.read_with(visual_cx, |pane, cx| pane.focus_handle(cx));

    assert!(
        visual_cx.update(|window, _| chat_focus_handle.is_focused(window)),
        "drag-selecting text must keep ChatView focused so copy shortcuts work"
    );

    // Single-clicking on the message clears selection and returns focus to composer.
    visual_cx.simulate_click(reply_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|window, _| composer_handle.is_focused(window)),
        "single-clicking in the transcript area must return focus to composer input"
    );

    // 5. Hibernating Tab B, switching to it, and resuming it focuses composer input.
    store.update(visual_cx, |store, cx| {
        store.hibernate_chat(&chat_b.chat_id, cx);
        store.select_chat(&chat_b.chat_id, cx);
    });

    visual_cx.run_until_parked();

    visual_cx.update(|window, cx| {
        window.focus(&root_handle, cx);
    });

    store.update(visual_cx, |store, cx| {
        store.resume_chat(&chat_b.chat_id, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|window, _| composer_handle.is_focused(window)),
        "resuming a hibernated chat tab must focus the composer input"
    );
}

#[gpui::test]
async fn submitting_prompt_shows_optimistic_bubble_before_background_trust_and_dispatch(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");

    fs::write(
        project_dir.path().join(".mcp.json"),
        "{\"mcpServers\":{\"local\":{\"command\":\"node\"}}}\n",
    )
    .expect("write .mcp.json");

    let bridge =
        AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(mock_streaming_factory()))
            .expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("InstantSendRepo".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Instant Bubble Check".to_string()),
                cx,
            )
            .expect("create chat");
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Instant first message", window, cx);
        composer.submit_current(window, cx);
    });

    // Immediately after submit_current (before background trust scanning completes),
    // the optimistic user bubble and cleared draft must already be visible.
    let (user_texts, phase_after_submit, trust_modal_open_yet, remaining_draft) =
        view.read_with(visual_cx, |v, cx| {
            let ws_view = v.workspace_view().read(cx);

            let chat_view = ws_view.active_chat_view().expect("active chat view");

            let texts: Vec<String> = chat_view
                .read(cx)
                .rows()
                .iter()
                .filter_map(|row| match row.as_ref() {
                    PreparedRow::UserMessage(user) => Some(user.text.to_string()),
                    _ => None,
                })
                .collect();

            (
                texts,
                chat_view.read(cx).slots().phase,
                ws_view.has_pending_trust_modal(),
                ws_view.composer_view().read(cx).draft_text_for_test(cx),
            )
        });

    assert_eq!(user_texts, vec!["Instant first message".to_string()]);
    assert_eq!(phase_after_submit, ChatPhase::Starting);
    assert!(
        !trust_modal_open_yet,
        "workspace trust scan must run in the background without blocking prompt submit"
    );
    assert!(remaining_draft.is_empty());

    // Once background trust scanning finishes, the trust modal opens for .mcp.json.
    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("modal-card:workspace-trust-modal")
                .is_some()
        })
        .await,
        "WorkspaceTrust modal must open after background trust scanning completes"
    );

    click_debug_no_park(visual_cx, "trust-approve-btn");

    let mut turn_1_done = false;

    for _ in 0..120 {
        visual_cx.run_until_parked();

        turn_1_done = view.read_with(visual_cx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .active_chat_view()
                .is_some_and(|chat| {
                    chat.read(cx).slots().phase == ChatPhase::Ready
                        && chat
                            .read(cx)
                            .rows()
                            .iter()
                            .any(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                })
        });

        if turn_1_done {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(turn_1_done, "first turn must finish and return to Ready");

    // Second send on the now-live chat must also show the optimistic bubble and enter Prompting
    // synchronously inside submit_current before the runtime task runs.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Instant live follow-up", window, cx);
        composer.submit_current(window, cx);
    });

    let (turn_2_users, turn_2_phase) = view.read_with(visual_cx, |v, cx| {
        let chat_view = v
            .workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat view");

        let texts: Vec<String> = chat_view
            .read(cx)
            .rows()
            .iter()
            .filter_map(|row| match row.as_ref() {
                PreparedRow::UserMessage(user) => Some(user.text.to_string()),
                _ => None,
            })
            .collect();

        (texts, chat_view.read(cx).slots().phase)
    });

    assert_eq!(
        turn_2_users,
        vec![
            "Instant first message".to_string(),
            "Instant live follow-up".to_string(),
        ]
    );
    assert_eq!(turn_2_phase, ChatPhase::Prompting);
}

#[gpui::test]
async fn external_sessions_import_preview_batch_tombstones_and_hot_reload_roundtrip(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = TempDir::new().expect("workspace dir");
    let other_dir = TempDir::new().expect("other dir");
    let claude_root = TempDir::new().expect("claude root");
    let codex_root = TempDir::new().expect("codex root");

    let ws_cwd = workspace_dir.path().to_string_lossy().to_string();
    let other_cwd = other_dir.path().to_string_lossy().to_string();

    // Seed Claude session matching workspace + one from another folder.
    let claude_proj_dir = claude_root.path().join("projects").join("demo-ws");

    fs::create_dir_all(&claude_proj_dir).expect("create claude projects dir");

    let claude_file = claude_proj_dir.join("claude-ext-1.jsonl");

    let claude_lines = [
        serde_json::json!({
            "type": "user",
            "cwd": ws_cwd,
            "gitBranch": "main",
            "timestamp": "2026-04-10T10:00:00Z",
            "message": { "role": "user", "content": "Inspect the build script" }
        })
        .to_string(),
        serde_json::json!({
            "type": "assistant",
            "cwd": ws_cwd,
            "timestamp": "2026-04-10T10:00:05Z",
            "message": {
                "role": "assistant",
                "model": "claude-sonnet-4-6",
                "content": [
                    { "type": "thinking", "thinking": "Reading build config" },
                    { "type": "text", "text": "The build script looks healthy." }
                ]
            }
        })
        .to_string(),
    ];

    fs::write(&claude_file, format!("{}\n", claude_lines.join("\n"))).expect("write claude jsonl");

    let claude_other_file = claude_proj_dir.join("claude-other-1.jsonl");

    let claude_other_line = serde_json::json!({
        "type": "user",
        "cwd": other_cwd,
        "timestamp": "2026-04-09T09:00:00Z",
        "message": { "role": "user", "content": "Unrelated repository work" }
    })
    .to_string();

    fs::write(&claude_other_file, format!("{claude_other_line}\n"))
        .expect("write other claude jsonl");

    // Seed Codex session matching workspace.
    let codex_day_dir = codex_root
        .path()
        .join("sessions")
        .join("2026")
        .join("04")
        .join("11");

    fs::create_dir_all(&codex_day_dir).expect("create codex sessions dir");

    let codex_file = codex_day_dir.join("rollout-2026-04-11T12-00-00-codex-ext-1.jsonl");

    let codex_lines = [
        serde_json::json!({
            "type": "session_meta",
            "timestamp": "2026-04-11T12:00:00Z",
            "payload": {
                "id": "codex-ext-1",
                "cwd": ws_cwd,
                "git": { "branch": "feat/import" }
            }
        })
        .to_string(),
        serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-04-11T12:00:02Z",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "Summarize codex history" }]
            }
        })
        .to_string(),
        serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-04-11T12:00:06Z",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "Codex history is ready." }]
            }
        })
        .to_string(),
    ];

    fs::write(&codex_file, format!("{}\n", codex_lines.join("\n"))).expect("write codex jsonl");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    bridge.set_external_scan_roots_override(Some(ExternalScanRootsOverride {
        claude_dirs: Some(vec![claude_root.path().to_path_buf()]),
        codex_dirs: Some(vec![codex_root.path().to_path_buf()]),
        antigravity_dirs: Some(Vec::new()),
    }));

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    // Add workspace + an initial blank chat so composer `/import` is active.
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store
        .update(visual_cx, |s, cx| {
            s.add_workspace(ws_cwd.clone(), Some("Demo Repo".to_string()), cx)
        })
        .expect("add workspace");

    let default_provider =
        store.read_with(visual_cx, |s, _| s.default_provider().map(|p| p.id.clone()));

    let blank_chat = store
        .update(visual_cx, |s, cx| {
            s.create_chat(Some(ws.id.clone()), default_provider, None, cx)
        })
        .expect("create initial chat");

    visual_cx.run_until_parked();

    // 1. Trigger `/import` from composer -> Settings opens on External Sessions and scans disk.
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/import", window, cx);
        composer.submit_current(window, cx);
    });

    let mut scanned = false;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if visual_cx
            .debug_bounds("external-session-row:claude-ext-1")
            .is_some()
            && visual_cx
                .debug_bounds("external-session-row:codex-ext-1")
                .is_some()
        {
            scanned = true;

            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        visual_cx
            .debug_bounds("settings-external-sessions-panel")
            .is_some(),
        "/import must open Settings directly to the External Sessions panel"
    );
    assert!(
        scanned,
        "workspace-scoped scan must list both claude-ext-1 and codex-ext-1"
    );
    assert!(
        visual_cx
            .debug_bounds("external-session-row:claude-other-1")
            .is_none(),
        "unrelated folder session must be hidden until All folders is toggled"
    );

    // 2. Toggle All folders -> unrelated session appears; toggle back off.
    click_debug_no_park(visual_cx, "external-sessions-all-folders-toggle");

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("external-session-row:claude-other-1")
            .is_some(),
        "toggling All folders must reveal sessions from other directories"
    );

    click_debug(visual_cx, "external-sessions-all-folders-toggle");

    assert!(
        visual_cx
            .debug_bounds("external-session-row:claude-other-1")
            .is_none()
    );

    // 3. Select Claude candidate, wait for preview, and run single lazy import.
    click_debug_no_park(visual_cx, "external-session-row:claude-ext-1");

    wait_until(visual_cx, 60, 10, |visual_cx| {
        visual_cx
            .debug_bounds("external-sessions-primary-action-btn")
            .is_some()
    })
    .await;

    click_debug_no_park(visual_cx, "external-sessions-primary-action-btn");

    let mut imported_claude_id: Option<ChatId> = None;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        imported_claude_id = bridge
            .list_workspace_chat_history(&ws.id)
            .await
            .expect("list workspace history")
            .into_iter()
            .find(|c| c.title.contains("Inspect the build script"))
            .map(|c| {
                assert_eq!(
                    c.lifecycle,
                    ChatLifecycle::Closed,
                    "newly imported external session must be saved as Closed"
                );

                c.chat_id
            });

        if imported_claude_id.is_some() {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    let claude_chat_id =
        imported_claude_id.expect("claude-ext-1 must be imported into SQLite history");

    assert!(
        store.read_with(visual_cx, |s, _| {
            !s.chats().iter().any(|c| c.chat_id == claude_chat_id)
                && s.active_chat_id() == Some(&blank_chat.chat_id)
        }),
        "single import must not automatically open the imported session"
    );
    assert!(
        visual_cx
            .debug_bounds("settings-external-sessions-panel")
            .is_some(),
        "Settings External Sessions panel must remain open after importing"
    );

    // 4. Batch import remaining Codex session via Import All button.
    let mut batch_ready = false;

    for _ in 0..60 {
        visual_cx.run_until_parked();

        if visual_cx
            .debug_bounds("external-sessions-import-all-btn")
            .is_some()
        {
            batch_ready = true;

            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        batch_ready,
        "Import All button must be visible for remaining codex session"
    );

    click_debug_no_park(visual_cx, "external-sessions-import-all-btn");

    let mut imported_codex_id: Option<ChatId> = None;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        imported_codex_id = bridge
            .list_workspace_chat_history(&ws.id)
            .await
            .expect("list workspace history")
            .into_iter()
            .find(|c| c.title.contains("Summarize codex history"))
            .map(|c| {
                assert_eq!(
                    c.lifecycle,
                    ChatLifecycle::Closed,
                    "batch-imported external session must be saved as Closed"
                );

                c.chat_id
            });

        if imported_codex_id.is_some()
            && visual_cx
                .debug_bounds("external-sessions-import-all-btn")
                .is_none()
        {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    let codex_chat_id = imported_codex_id.expect("codex-ext-1 must be batch-imported");

    assert!(
        visual_cx
            .debug_bounds("external-sessions-import-all-btn")
            .is_none(),
        "Import All button must hide once all workspace sessions are imported"
    );
    assert!(
        store.read_with(visual_cx, |s, _| {
            !s.chats().iter().any(|c| c.chat_id == claude_chat_id)
                && !s.chats().iter().any(|c| c.chat_id == codex_chat_id)
                && s.active_chat_id() == Some(&blank_chat.chat_id)
        }),
        "batch import must not automatically open imported sessions"
    );

    // 5. Delete imported Codex chat -> tombstone excludes it from Import All until Clear Deleted is clicked.
    store
        .update(visual_cx, |s, cx| s.delete_chat(&codex_chat_id, cx))
        .expect("delete imported codex chat");

    click_debug_no_park(visual_cx, "external-sessions-refresh-btn");

    let mut tombstone_visible = false;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if visual_cx
            .debug_bounds("external-sessions-clear-deleted-btn")
            .is_some()
            && visual_cx
                .debug_bounds("external-sessions-import-all-btn")
                .is_none()
        {
            tombstone_visible = true;

            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        tombstone_visible,
        "deleted imported session must be tombstoned (excluded from Import All) and show Clear Deleted button"
    );

    click_debug_no_park(visual_cx, "external-sessions-clear-deleted-btn");

    let mut codex_restored = false;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if visual_cx
            .debug_bounds("external-sessions-clear-deleted-btn")
            .is_none()
            && visual_cx
                .debug_bounds("external-sessions-import-all-btn")
                .is_some()
        {
            codex_restored = true;

            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        codex_restored,
        "clearing deleted tombstones must hide Clear Deleted and re-enable Import All for codex-ext-1"
    );

    // 6. Close settings, manually reopen imported Claude chat from history, and verify hydrated transcript renders.
    view.update(visual_cx, |v, cx| {
        v.overlays().update(cx, |o, cx| o.dismiss_dialogs(cx));
    });

    store
        .update(visual_cx, |s, cx| {
            s.reopen_chat_from_history(&claude_chat_id, cx)
        })
        .await
        .expect("reopen imported claude chat from history");

    let claude_phase = store.read_with(visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|c| c.chat_id == claude_chat_id)
            .map(|c| c.phase)
    });

    assert_eq!(
        claude_phase,
        Some(ChatPhase::Idle),
        "reopening an imported session must stay idle without starting a live subprocess"
    );

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| {
                v.workspace_view()
                    .read(cx)
                    .active_chat_view()
                    .is_some_and(|pane| {
                        pane.read(cx).rows().iter().any(|row| {
                            matches!(
                                row.as_ref(),
                                PreparedRow::AssistantMarkdown(msg)
                                    if msg
                                        .preview_text
                                        .as_deref()
                                        .is_some_and(|text| text.contains("The build script looks healthy."))
                            )
                        })
                    })
            })
        })
        .await,
        "hydrated Claude assistant message must load into ChatView"
    );

    let initial_assistant_texts: Vec<String> = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active imported chat view")
            .read(cx)
            .rows()
            .iter()
            .filter_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(msg) => {
                    msg.preview_text.as_ref().map(ToString::to_string)
                }
                _ => None,
            })
            .collect()
    });

    assert!(
        initial_assistant_texts
            .iter()
            .any(|text| text.contains("The build script looks healthy.")),
        "hydrated Claude assistant message must render in ChatView: {initial_assistant_texts:?}"
    );

    // 7. External Sync detection: append a new external turn on disk -> banner + sidebar amber dot.
    {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&claude_file)
            .expect("open claude jsonl for append");

        let appended_user = serde_json::json!({
            "type": "user",
            "cwd": ws_cwd,
            "timestamp": "2026-04-10T10:05:00Z",
            "message": { "role": "user", "content": "Run clippy too" }
        });

        let appended_assistant = serde_json::json!({
            "type": "assistant",
            "cwd": ws_cwd,
            "timestamp": "2026-04-10T10:05:05Z",
            "message": {
                "role": "assistant",
                "model": "claude-sonnet-4-6",
                "content": [{ "type": "text", "text": "Clippy passed with zero warnings." }]
            }
        });

        writeln!(file, "{appended_user}").expect("append user line");
        writeln!(file, "{appended_assistant}").expect("append assistant line");
    }

    let ws_view = view.read_with(visual_cx, |v, _| v.workspace_view().clone());

    // Default preference is off: triggering sync check runs zero detection and shows no banner.
    assert!(!store.read_with(visual_cx, |s, _| {
        s.preferences().monitor_external_session_changes
    }));

    ws_view.update(visual_cx, |ws, cx| {
        ws.trigger_external_sync_check_for_test(cx);
    });

    for _ in 0..20 {
        visual_cx.run_until_parked();

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    assert!(
        visual_cx.debug_bounds("external-sync-banner").is_none(),
        "external-sync-banner must stay hidden when monitoring toggle is off"
    );
    assert!(
        !store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|c| c.chat_id == claude_chat_id)
                .is_some_and(|c| c.has_external_update)
        }),
        "sidebar amber dot must stay off when monitoring toggle is off"
    );

    // Enabling the preference immediately runs external sync detection and surfaces the banner.
    store.update(visual_cx, |store, cx| {
        store.set_monitor_external_session_changes(true, cx);
    });

    let mut banner_appeared = false;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if visual_cx.debug_bounds("external-sync-banner").is_some() {
            banner_appeared = true;

            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        banner_appeared,
        "external file modification must surface external-sync-banner"
    );

    let has_sidebar_dot = store.read_with(visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|c| c.chat_id == claude_chat_id)
            .is_some_and(|c| c.has_external_update)
    });

    assert!(
        has_sidebar_dot,
        "external file modification must set has_external_update for sidebar dot"
    );

    // Turning monitoring back off clears the banner and dot immediately; re-enabling restores them.
    store.update(visual_cx, |store, cx| {
        store.set_monitor_external_session_changes(false, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("external-sync-banner").is_none(),
        "disabling monitoring must immediately hide active external-sync-banner"
    );
    assert!(
        !store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|c| c.chat_id == claude_chat_id)
                .is_some_and(|c| c.has_external_update)
        }),
        "disabling monitoring must immediately clear sidebar amber dot"
    );

    store.update(visual_cx, |store, cx| {
        store.set_monitor_external_session_changes(true, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("external-sync-banner").is_some()
        })
        .await,
        "re-enabling monitoring must re-detect unmodified pending external changes"
    );

    // 8. Dismiss hides banner & clears dot until another external write arrives.
    // Let earlier Settings import toasts expire so the top-right ToastViewport does not occlude
    // the banner's right-aligned Dismiss button.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(4_500));

    visual_cx.run_until_parked();

    click_debug_no_park(visual_cx, "external-sync-dismiss-btn");

    wait_until(visual_cx, 60, 10, |visual_cx| {
        visual_cx.debug_bounds("external-sync-banner").is_none()
    })
    .await;

    assert!(
        visual_cx.debug_bounds("external-sync-banner").is_none(),
        "dismissing external sync must hide the banner"
    );
    assert!(
        !store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|c| c.chat_id == claude_chat_id)
                .is_some_and(|c| c.has_external_update)
        }),
        "dismissing external sync must clear sidebar amber dot"
    );

    // 9. Another external write supersedes dismissed watermark -> Reload hot-reloads transcript!
    {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&claude_file)
            .expect("open claude jsonl for second append");

        let second_assistant = serde_json::json!({
            "type": "assistant",
            "cwd": ws_cwd,
            "timestamp": "2026-04-10T10:06:00Z",
            "message": {
                "role": "assistant",
                "model": "claude-sonnet-4-6",
                "content": [{ "type": "text", "text": "Final hot-reloaded external message." }]
            }
        });

        writeln!(file, "{second_assistant}").expect("append second assistant line");
    }

    ws_view.update(visual_cx, |ws, cx| {
        ws.trigger_external_sync_check_for_test(cx);
    });

    let mut banner_reappeared = false;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if visual_cx.debug_bounds("external-sync-banner").is_some() {
            banner_reappeared = true;

            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        banner_reappeared,
        "newer external write must supersede dismissed watermark and show banner again"
    );

    click_debug_no_park(visual_cx, "external-sync-reload-btn");

    let mut reloaded_rendered = false;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        let texts: Vec<String> = view.read_with(visual_cx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .active_chat_view()
                .map(|chat_view| {
                    chat_view
                        .read(cx)
                        .rows()
                        .iter()
                        .filter_map(|row| match row.as_ref() {
                            PreparedRow::AssistantMarkdown(msg) => {
                                msg.preview_text.as_ref().map(ToString::to_string)
                            }
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default()
        });

        if texts
            .iter()
            .any(|text| text.contains("Final hot-reloaded external message."))
            && visual_cx.debug_bounds("external-sync-banner").is_none()
        {
            reloaded_rendered = true;

            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        reloaded_rendered,
        "clicking Reload must re-hydrate the updated external transcript and clear the banner"
    );
}

struct ScriptedSubagentState {
    events_tx: Mutex<Option<mpsc::UnboundedSender<ClientEvent>>>,
    turn_release: Mutex<Option<oneshot::Sender<()>>>,
    stopped_subagents: Mutex<Vec<SubagentId>>,
}

struct ScriptedSubagentClient {
    state: Arc<ScriptedSubagentState>,
}

impl TestAgentClient for ScriptedSubagentClient {
    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        _prompt: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let state = Arc::clone(&self.state);

        Box::pin(async move {
            let (release_tx, release_rx) = oneshot::channel();

            *state.turn_release.lock() = Some(release_tx);

            let _ = release_rx.await;

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }

    fn cancel_turn(
        &self,
        _external_chat_id: ExternalChatId,
    ) -> BoxFuture<'_, Result<(), ChatError>> {
        let state = Arc::clone(&self.state);

        Box::pin(async move {
            if let Some(tx) = state.turn_release.lock().take() {
                let _ = tx.send(());
            }

            Ok(())
        })
    }

    fn stop_subagent(
        &self,
        _external_chat_id: ExternalChatId,
        subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<SubagentStopOutcome, ChatError>> {
        let state = Arc::clone(&self.state);

        Box::pin(async move {
            state.stopped_subagents.lock().push(subagent_id);

            Ok(SubagentStopOutcome::Stopped)
        })
    }
}

#[gpui::test]
async fn subagent_end_to_end_live_stream_rebind_nesting_needs_you_stop_and_dormant_reload(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");

    let state = Arc::new(ScriptedSubagentState {
        events_tx: Mutex::new(None),
        turn_release: Mutex::new(None),
        stopped_subagents: Mutex::new(Vec::new()),
    });

    let state_for_factory = Arc::clone(&state);

    let bridge = AppRuntime::open_in_memory_with_factory(
        data_dir.path(),
        Some(simple_client_factory(move |tx| {
            *state_for_factory.events_tx.lock() = Some(tx);

            ScriptedSubagentClient {
                state: Arc::clone(&state_for_factory),
            }
        })),
    )
    .expect("open runtime bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| v.state().read(cx).runtime_ready())
        })
        .await,
        "runtime must boot"
    );

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (ws_id, chat_id) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("SubagentRepo".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Subagent E2E".to_string()),
                cx,
            )
            .expect("create chat");

        (ws.id, chat.chat_id)
    });

    let _ = ws_id;

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Investigate auth across modules", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |_| state.events_tx.lock().is_some()).await,
        "mock client must start and expose events channel"
    );

    let tx = state.events_tx.lock().as_ref().expect("events tx").clone();

    // 1. Spawn a provisional subagent and verify standalone card renders; ActiveSubagentsBar
    // stays hidden while the inline card is still visible in the viewport.
    let mut provisional_delta = SubagentDelta::new(SubagentId::from("provisional:t1"));

    provisional_delta.label = Some("Auth Explorer".to_string());
    provisional_delta.agent_type = Some("Explore".to_string());
    provisional_delta.model = Some("claude-sonnet".to_string());
    provisional_delta.status = Some(SubagentStatus::Running);
    provisional_delta.started_at_ms = Some(now_ms().saturating_sub(2_000));

    provisional_delta.current_operation = FieldPatch::Set(SubagentOperation {
        tool_name: "Read".to_string(),
        summary: Some("src/auth.rs".to_string()),
    });

    provisional_delta.can_stop = Some(true);
    provisional_delta.has_transcript = Some(true);

    tx.send(ClientEvent::SubagentUpserted(provisional_delta))
        .expect("send provisional subagent");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-card:provisional:t1").is_some()
        })
        .await,
        "standalone subagent card must render while running"
    );

    assert!(
        visual_cx.debug_bounds("active-subagents-bar").is_none(),
        "ActiveSubagentsBar must stay undocked while the inline subagent card is visible"
    );

    // 2. Click inline card header to toggle inline preview without opening SubagentSheet.
    click_debug(visual_cx, "subagent-card-header:provisional:t1");

    assert!(
        visual_cx.debug_bounds("subagent-sheet-drawer").is_none(),
        "clicking card header must toggle inline preview, not open sheet"
    );

    // 3. Click open-details button to open SubagentSheet and stream live child deltas.
    click_debug_no_park(visual_cx, "subagent-card-open:provisional:t1");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-sheet-drawer").is_some()
        })
        .await,
        "clicking open button must open SubagentSheet"
    );

    tx.send(ClientEvent::SubagentTranscript {
        subagent_id: SubagentId::from("provisional:t1"),
        parent_subagent_id: None,
        event: TranscriptEvent::AssistantTextDelta("Investigating auth module".to_string()),
    })
    .expect("send child delta");

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| {
                v.workspace_view()
                    .read(cx)
                    .subagent_sheet()
                    .is_some_and(|sheet| {
                        sheet
                            .read(cx)
                            .chat_view()
                            .read(cx)
                            .rows()
                            .iter()
                            .any(|row| match row.as_ref() {
                                PreparedRow::AssistantMarkdown(msg) => msg
                                    .preview_text
                                    .as_deref()
                                    .is_some_and(|text| text.contains("Investigating auth module")),
                                _ => false,
                            })
                    })
            })
        })
        .await,
        "SubagentSheet must stream live assistant deltas"
    );

    // 4. Rebind provisional:t1 -> agent-canon-1 while sheet is open and continue streaming.
    tx.send(ClientEvent::SubagentRebound {
        from_subagent_id: SubagentId::from("provisional:t1"),
        to_subagent_id: SubagentId::from("agent-canon-1"),
    })
    .expect("send rebind");

    tx.send(ClientEvent::SubagentTranscript {
        subagent_id: SubagentId::from("agent-canon-1"),
        parent_subagent_id: None,
        event: TranscriptEvent::AssistantTextDelta(" and checking tokens.".to_string()),
    })
    .expect("send post-rebind delta");

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| {
                v.workspace_view()
                    .read(cx)
                    .subagent_sheet()
                    .is_some_and(|sheet| {
                        let s = sheet.read(cx);

                        s.active_subagent_id().as_str() == "agent-canon-1"
                            && s.chat_view()
                                .read(cx)
                                .rows()
                                .iter()
                                .any(|row| match row.as_ref() {
                                    PreparedRow::AssistantMarkdown(msg) => {
                                        msg.preview_text.as_deref().is_some_and(|text| {
                                            text.contains(
                                                "Investigating auth module and checking tokens.",
                                            )
                                        })
                                    }
                                    _ => false,
                                })
                    })
            })
        })
        .await,
        "open SubagentSheet must migrate cleanly across provisional->canonical rebind"
    );

    // 5. Spawn nested grandchild subagent, drill down from inside sheet, then return via breadcrumb.
    let mut grand_delta = SubagentDelta::new(SubagentId::from("grand-1"));

    grand_delta.parent_subagent_id = Some(SubagentId::from("agent-canon-1"));
    grand_delta.label = Some("Token Verifier".to_string());
    grand_delta.status = Some(SubagentStatus::Running);
    grand_delta.can_stop = Some(true);
    grand_delta.has_transcript = Some(true);

    tx.send(ClientEvent::SubagentUpserted(grand_delta))
        .expect("send grandchild subagent");

    tx.send(ClientEvent::SubagentTranscript {
        subagent_id: SubagentId::from("grand-1"),
        parent_subagent_id: Some(SubagentId::from("agent-canon-1")),
        event: TranscriptEvent::AssistantTextDelta("Verified JWT signatures.".to_string()),
    })
    .expect("send grandchild text");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-card-open:grand-1").is_some()
        })
        .await,
        "nested grandchild card must appear inside parent SubagentSheet"
    );

    click_debug_no_park(visual_cx, "subagent-card-open:grand-1");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-sheet-parent:agent-canon-1")
                .is_some()
                && view.read_with(vcx, |v, cx| {
                    v.workspace_view()
                        .read(cx)
                        .subagent_sheet()
                        .is_some_and(|sheet| {
                            sheet.read(cx).active_subagent_id().as_str() == "grand-1"
                        })
                })
        })
        .await,
        "drilling into grandchild must switch sheet and show parent breadcrumb"
    );

    click_debug_no_park(visual_cx, "subagent-sheet-parent:agent-canon-1");

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| {
                v.workspace_view()
                    .read(cx)
                    .subagent_sheet()
                    .is_some_and(|sheet| {
                        sheet.read(cx).active_subagent_id().as_str() == "agent-canon-1"
                    })
            })
        })
        .await,
        "clicking parent breadcrumb must navigate back to parent subagent"
    );

    // 6. Emit a permission prompt from grand-1 while viewing agent-canon-1 -> needsYou banner jumps!
    let (perm_tx, _perm_rx) = oneshot::channel();

    tx.send(ClientEvent::PermissionRequested {
        prompt: PermissionPrompt {
            permission_request_id: "perm-grand-1".to_string(),
            tool_call_id: ToolCallId::from("tc-grand-1"),
            title: "Run cargo test".to_string(),
            tool_type: ToolCallType::Execute,
            raw_input_preview: Some("cargo test".to_string()),
            is_question: false,
            subagent_id: Some(SubagentId::from("grand-1")),
            subagent_label: Some("Token Verifier".to_string()),
            options: vec![PermissionOption {
                option_id: "allow".to_string(),
                name: "Allow".to_string(),
                option_type: PermissionOptionType::AllowOnce,
                warning: None,
            }],
            mcp_target: None,
        },
        responder: perm_tx,
    })
    .expect("send subagent permission");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-sheet-needs-you-banner")
                .is_some()
        })
        .await,
        "needsYou banner must appear when another subagent awaits approval"
    );

    click_debug_no_park(visual_cx, "subagent-sheet-needs-you-jump");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-sheet-prompts-slot").is_some()
                && vcx
                    .debug_bounds("subagent-sheet-needs-you-banner")
                    .is_none()
                && view.read_with(vcx, |v, cx| {
                    v.workspace_view()
                        .read(cx)
                        .subagent_sheet()
                        .is_some_and(|sheet| {
                            sheet.read(cx).active_subagent_id().as_str() == "grand-1"
                        })
                })
        })
        .await,
        "clicking Jump must switch to grand-1 and render its scoped approval card"
    );

    // 7. Close sheet -> composer renders clickable subagent pill -> click pill reopens grand-1!
    click_debug_no_park(visual_cx, "subagent-sheet-close-btn");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-sheet-drawer").is_none()
                && vcx.debug_bounds("prompt-subagent-pill:grand-1").is_some()
        })
        .await,
        "closing sheet must show clickable subagent pill in main composer"
    );

    click_debug_no_park(visual_cx, "prompt-subagent-pill:grand-1");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-sheet-drawer").is_some()
                && view.read_with(vcx, |v, cx| {
                    v.workspace_view()
                        .read(cx)
                        .subagent_sheet()
                        .is_some_and(|sheet| {
                            sheet.read(cx).active_subagent_id().as_str() == "grand-1"
                        })
                })
        })
        .await,
        "clicking permission subagent pill must open SubagentSheet for that subagent"
    );

    // 8. Click Stop inside SubagentSheet and verify driver receives stop_subagent("grand-1").
    click_debug_no_park(visual_cx, "subagent-sheet-stop-btn");

    assert!(
        pump_until(visual_cx, |_| {
            state
                .stopped_subagents
                .lock()
                .iter()
                .any(|id| id.as_str() == "grand-1")
        })
        .await,
        "clicking Stop must invoke AgentClient::stop_subagent"
    );

    // 8b. Stream tall main-chat output so the active subagent card scrolls out of view above
    // the viewport; ActiveSubagentsBar must dock above the composer, then dismiss on settle.
    click_debug_no_park(visual_cx, "subagent-sheet-close-btn");

    let tall_body: String = (0..60)
        .map(|i| format!("Long streaming status update paragraph #{i}\n\n"))
        .collect();

    tx.send(ClientEvent::AssistantTextDelta { delta: tall_body })
        .expect("send tall assistant text");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("active-subagents-bar").is_some()
        })
        .await,
        "ActiveSubagentsBar must dock above the composer once the inline card scrolls out of view"
    );

    // Settle both subagents and release the turn; ActiveSubagentsBar must disappear.
    let mut done_grand = SubagentDelta::new(SubagentId::from("grand-1"));

    done_grand.status = Some(SubagentStatus::Stopped);

    let mut done_parent = SubagentDelta::new(SubagentId::from("agent-canon-1"));

    done_parent.status = Some(SubagentStatus::Completed);
    done_parent.last_message = Some("Auth review complete.".to_string());

    tx.send(ClientEvent::SubagentUpserted(done_grand))
        .expect("settle grand");

    tx.send(ClientEvent::SubagentUpserted(done_parent))
        .expect("settle parent");

    if let Some(release) = state.turn_release.lock().take() {
        let _ = release.send(());
    }

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("active-subagents-bar").is_none()
        })
        .await,
        "ActiveSubagentsBar must dismiss once all subagents settle"
    );

    // 9. Verify dormant SQLite reload returns persisted transcript items.
    let (dormant_tx, dormant_rx) = std_mpsc::channel();

    visual_cx.update(|_window, cx| {
        bridge.open_subagent(
            chat_id.clone(),
            SubagentId::from("agent-canon-1"),
            Some(50),
            cx,
            move |opened, _cx| {
                let has_text = opened.is_some_and(|entry| {
                    entry
                        .prepared_view
                        .snapshot()
                        .items
                        .iter()
                        .any(|item| match item {
                            TranscriptItem::AssistantMessage(msg) => msg
                                .text
                                .contains("Investigating auth module and checking tokens."),
                            _ => false,
                        })
                });

                let _ = dormant_tx.send(has_text);
            },
        );
    });

    assert!(
        pump_until(visual_cx, |_| dormant_rx.try_recv().ok() == Some(true)).await,
        "reopening settled subagent must return persisted transcript items"
    );
}

#[gpui::test]
async fn background_subagent_approval_notification_includes_subagent_label_prefix(
    cx: &mut TestAppContext,
) {
    use crate::notifications::{DesktopNotification, DesktopNotificationType};

    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open bridge");

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let captured = Arc::new(Mutex::new(Vec::<DesktopNotification>::new()));
    let sink = Arc::clone(&captured);
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let bg_chat_id = store.update(visual_cx, |store, cx| {
        store.set_notification_sink_for_test(Some(Rc::new(move |note| {
            sink.lock().push(note);
        })));

        let ws = store
            .add_workspace(
                "/tmp/notif-subagent".to_string(),
                Some("Repo".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_a = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Background Chat".to_string()),
                cx,
            )
            .expect("chat a");

        let _chat_b = store
            .create_chat(Some(ws.id), None, Some("Foreground Chat".to_string()), cx)
            .expect("chat b");

        chat_a.chat_id
    });

    visual_cx.run_until_parked();

    store.update(visual_cx, |store, cx| {
        store.update_chat_phase_with_approval_subagent(
            &bg_chat_id,
            ChatPhase::AwaitingPermission,
            Some("Codebase Explorer"),
            cx,
        );
    });

    let notes = captured.lock().clone();

    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].ty, DesktopNotificationType::ApprovalNeeded);
    assert!(
        notes[0].body.starts_with("[Codebase Explorer] "),
        "subagent approval notification body must include [subagent_label] prefix, got: {}",
        notes[0].body
    );
}

#[gpui::test]
async fn antigravity_startup_and_resume_preserve_provider_defaults_and_saved_options(
    cx: &mut TestAppContext,
) {
    use nmd_storage::provider::{
        ModelThoughtLevelSpec, ModelThoughtLevelsPolicy, ProviderModelSettings,
    };

    struct AntigravityDefaultsClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        call_log: Arc<Mutex<Vec<String>>>,
        options: Arc<Mutex<Vec<ChatConfigOption>>>,
    }

    impl TestAgentClient for AntigravityDefaultsClient {
        fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
            Box::pin(async {
                Ok(InitializeOutcome {
                    agent_name: Some("MockAntigravity".to_string()),
                    agent_version: Some("1.5.25".to_string()),
                    capabilities: ClientCapabilities {
                        supports_images: true,
                        supports_load: true,
                        supports_resume: true,
                        supports_fork: true,
                        supports_list: true,
                        supports_additional_dirs: true,
                        ..ClientCapabilities::default()
                    },
                })
            })
        }

        fn start_chat(
            &self,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            let initial_options = self.options.lock().clone();

            Box::pin(async move {
                Ok(ChatSessionStart {
                    external_chat_id: ExternalChatId::from("agy-fresh-1"),
                    config_options: initial_options,
                    commands: Vec::new(),
                })
            })
        }

        fn load_chat(
            &self,
            external_chat_id: ExternalChatId,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            let initial_options = self.options.lock().clone();

            Box::pin(async move {
                Ok(ChatSessionStart {
                    external_chat_id,
                    config_options: initial_options,
                    commands: Vec::new(),
                })
            })
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let call_log = Arc::clone(&self.call_log);
            let tx = self.events_tx.clone();

            Box::pin(async move {
                call_log
                    .lock()
                    .push(format!("send_prompt:{}", submission.text));

                let _ = tx.send(ClientEvent::AssistantTextDelta {
                    delta: "ok".to_string(),
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn set_mode(
            &self,
            _external_chat_id: ExternalChatId,
            mode_id: String,
        ) -> BoxFuture<'_, Result<(), ChatError>> {
            let call_log = Arc::clone(&self.call_log);
            let options = Arc::clone(&self.options);
            let tx = self.events_tx.clone();

            Box::pin(async move {
                call_log.lock().push(format!("set_mode:{mode_id}"));

                let snapshot = {
                    let mut guard = options.lock();

                    for opt in guard.iter_mut() {
                        if opt.id == "mode" {
                            opt.current_value = mode_id.clone();
                        }
                    }

                    guard.clone()
                };

                let _ = tx.send(ClientEvent::ModeChanged { mode_id });
                let _ = tx.send(ClientEvent::ConfigOptionsUpdated(snapshot));

                Ok(())
            })
        }

        fn set_config_option(
            &self,
            _external_chat_id: ExternalChatId,
            config_id: String,
            value: String,
        ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
            let call_log = Arc::clone(&self.call_log);
            let options = Arc::clone(&self.options);
            let tx = self.events_tx.clone();

            Box::pin(async move {
                call_log
                    .lock()
                    .push(format!("set_config:{config_id}={value}"));

                let snapshot = {
                    let mut guard = options.lock();

                    for opt in guard.iter_mut() {
                        if opt.id == config_id {
                            opt.current_value = value.clone();
                        }
                    }

                    guard.clone()
                };

                let _ = tx.send(ClientEvent::ConfigOptionsUpdated(snapshot.clone()));

                Ok(snapshot)
            })
        }
    }

    let temp_dir = TempDir::new().expect("temp dir");
    let workspace_dir = temp_dir.path().join("agy-defaults-repo");

    fs::create_dir_all(&workspace_dir).expect("create workspace dir");

    let call_log = Arc::new(Mutex::new(Vec::new()));

    let harness_defaults = vec![
        ChatConfigOption::select(
            "model",
            "Model",
            "gemini-4-neon",
            vec![
                ConfigSelectOption::new("gemini-4-neon", "Gemini 4 Neon"),
                ConfigSelectOption::new("claude-opus-5-5", "Claude Opus 5.5"),
            ],
        ),
        ChatConfigOption::select(
            "thought_level",
            "Thinking Level",
            "high",
            vec![
                ConfigSelectOption::new("low", "Low"),
                ConfigSelectOption::new("high", "High"),
                ConfigSelectOption::new("xhigh", "Extra"),
            ],
        ),
        ChatConfigOption::select(
            "mode",
            "Mode",
            "default",
            vec![
                ConfigSelectOption::new("default", "Default"),
                ConfigSelectOption::new("accept-edits", "Accept edits"),
                ConfigSelectOption::new("auto", "Auto"),
                ConfigSelectOption::new("plan", "Plan"),
            ],
        ),
    ];

    let call_log_for_factory = Arc::clone(&call_log);

    let factory = simple_client_factory(move |events_tx| AntigravityDefaultsClient {
        events_tx,
        call_log: Arc::clone(&call_log_for_factory),
        options: Arc::new(Mutex::new(harness_defaults.clone())),
    });

    let bridge = AppRuntime::open_in_memory_with_factory(temp_dir.path(), Some(factory))
        .expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let (store, composer) = view.read_with(visual_cx, |main_view, cx| {
        (
            main_view.state().clone(),
            main_view.workspace_view().read(cx).composer_view().clone(),
        )
    });

    // Configure Antigravity with default_mode = None (UI Auto) and per-model Extra thought level.
    let (save_antigravity_task, ws_id) = store.update(visual_cx, |s, cx| {
        let mut antigravity = s
            .provider_by_id(&ProviderId::from("antigravity"))
            .cloned()
            .expect("builtin antigravity");

        let mut specs = BTreeMap::new();

        specs.insert(
            "gemini-4-neon".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Inherit,
                default_level: Some("xhigh".to_string()),
            },
        );

        antigravity.models = Some(ProviderModelSettings {
            default_mode: None,
            model_thought_specs: specs,
            ..ProviderModelSettings::default()
        });

        let save_task = s.save_provider(antigravity, cx);

        s.set_provider_discovered_models(
            ProviderId::from("antigravity"),
            vec![DiscoveredProviderModel {
                slug: "gemini-4-neon".to_string(),
                name: "Gemini 4 Neon".to_string(),
                description: None,
                is_default: Some(true),
                options: Some(vec![ModelOptionDescriptor::Select {
                    id: "thought_level".to_string(),
                    label: "Thinking Level".to_string(),
                    description: None,
                    choices: vec![
                        ModelOptionChoice {
                            value: "low".to_string(),
                            label: "Low".to_string(),
                            description: None,
                            is_default: Some(false),
                        },
                        ModelOptionChoice {
                            value: "high".to_string(),
                            label: "High".to_string(),
                            description: None,
                            is_default: Some(true),
                        },
                        ModelOptionChoice {
                            value: "xhigh".to_string(),
                            label: "Extra".to_string(),
                            description: None,
                            is_default: Some(false),
                        },
                    ],
                }]),
            }],
            cx,
        );

        let ws_id = s
            .add_workspace(workspace_dir.to_string_lossy().into_owned(), None, cx)
            .expect("add workspace")
            .id;

        (save_task, ws_id)
    });

    save_antigravity_task.await.expect("save antigravity");

    // 1. Fresh Antigravity tab must show Auto + Extra before start and preserve them after start.
    let fresh_chat_id = store
        .update(visual_cx, |s, cx| {
            s.create_chat(
                Some(ws_id.clone()),
                Some(ProviderId::from("antigravity")),
                None,
                cx,
            )
            .expect("create fresh antigravity chat")
        })
        .chat_id;

    visual_cx.run_until_parked();

    let option_value = |vcx: &mut VisualTestContext, id: &str| -> Option<String> {
        composer.read_with(vcx, |c, _| {
            c.session_config_options_for_test()
                .iter()
                .find(|opt| opt.id == id)
                .map(|opt| opt.current_value.clone())
        })
    };

    assert_eq!(option_value(visual_cx, "mode").as_deref(), Some("auto"));
    assert_eq!(
        option_value(visual_cx, "thought_level").as_deref(),
        Some("xhigh")
    );

    composer.update(visual_cx, |_c, cx| {
        cx.emit(ComposerEvent::SubmitPrompt {
            text: "first".to_string(),
            attachments: Vec::new(),
            references: Vec::new(),
            steer: false,
        });
    });

    assert!(
        pump_until(visual_cx, |_| {
            call_log
                .lock()
                .iter()
                .any(|entry| entry == "send_prompt:first")
        })
        .await,
        "fresh Antigravity prompt must complete"
    );

    assert_eq!(
        *call_log.lock(),
        vec![
            "set_mode:auto".to_string(),
            "set_config:thought_level=xhigh".to_string(),
            "send_prompt:first".to_string(),
        ],
        "fresh Antigravity start must push Auto mode and Extra thought level before prompt"
    );

    assert!(
        pump_until(visual_cx, |vcx| {
            option_value(vcx, "mode").as_deref() == Some("auto")
                && option_value(vcx, "thought_level").as_deref() == Some("xhigh")
        })
        .await,
        "live composer must remain on Auto and Extra after fresh start"
    );

    // 2. Hibernating and resuming an existing Antigravity chat (non-local external_chat_id)
    //    must restore saved selections instead of resetting to harness defaults (default/high).
    composer.update(visual_cx, |_c, cx| {
        cx.emit(ComposerEvent::SetMode("accept-edits".to_string()));

        cx.emit(ComposerEvent::SetConfigOption {
            config_id: "thought_level".to_string(),
            value: "low".to_string(),
        });
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            option_value(vcx, "mode").as_deref() == Some("accept-edits")
                && option_value(vcx, "thought_level").as_deref() == Some("low")
        })
        .await,
        "manual live option switches must apply before hibernation"
    );

    call_log.lock().clear();

    store.update(visual_cx, |s, cx| {
        s.hibernate_chat(&fresh_chat_id, cx);
    });

    assert!(
        pump_until(visual_cx, |_| !bridge.is_chat_live(&fresh_chat_id)).await,
        "hibernated chat must detach live client"
    );

    store.update(visual_cx, |s, cx| {
        s.resume_chat(&fresh_chat_id, cx);
    });

    assert!(
        pump_until(visual_cx, |_| {
            call_log.lock().len() >= 2
                && call_log.lock().iter().any(|e| e == "set_mode:accept-edits")
                && call_log
                    .lock()
                    .iter()
                    .any(|e| e == "set_config:thought_level=low")
        })
        .await,
        "resumed Antigravity warm-up must reconcile saved accept-edits + low onto harness"
    );

    assert!(
        pump_until(visual_cx, |vcx| {
            option_value(vcx, "mode").as_deref() == Some("accept-edits")
                && option_value(vcx, "thought_level").as_deref() == Some("low")
        })
        .await,
        "composer must stay on saved accept-edits + low after resume warm-up"
    );
}

fn make_solid_image_bytes(
    width: u32,
    height: u32,
    rgba: [u8; 4],
    format: RasterImageFormat,
) -> Vec<u8> {
    let img = ImageBuffer::from_pixel(width, height, Rgba(rgba));

    let mut bytes = Vec::new();

    img.write_to(&mut Cursor::new(&mut bytes), format)
        .expect("encode test image");

    bytes
}

#[gpui::test]
async fn composer_clipboard_paste_images_files_limit_and_generation_guard(cx: &mut TestAppContext) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");

    let png_a = project_dir.path().join("shot.png");
    let bmp_file = project_dir.path().join("capture.bmp");
    let svg_file = project_dir.path().join("diagram.svg");
    let rust_file = project_dir.path().join("notes.rs");
    let sub_dir = project_dir.path().join("docs_dir");

    fs::write(
        &png_a,
        make_solid_image_bytes(4, 4, [10, 20, 30, 255], RasterImageFormat::Png),
    )
    .unwrap();

    fs::write(
        &bmp_file,
        make_solid_image_bytes(4, 4, [40, 50, 60, 255], RasterImageFormat::Bmp),
    )
    .unwrap();

    fs::write(
        &svg_file,
        "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
    )
    .unwrap();

    fs::write(&rust_file, "fn main() {}\n").unwrap();
    fs::create_dir(&sub_dir).unwrap();

    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("Paste Repo".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let _chat_id = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Clipboard Paste Test".to_string()),
                cx,
            )
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let errors_clone = Arc::clone(&errors);

    let _sub = visual_cx.update(|_window, cx| {
        cx.subscribe(&composer, move |_composer, event, _cx| {
            if let ComposerEvent::AttachmentError { title, .. } = event {
                errors_clone.lock().push(title.to_string());
            }
        })
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        window.focus(&composer.input_focus_handle(cx), cx);
    });

    visual_cx.run_until_parked();

    // 1. Pasting raw BMP screenshot bytes (Windows CF_DIB fallback) transcodes to PNG without error.
    let clipboard_bmp = make_solid_image_bytes(6, 6, [200, 100, 50, 255], RasterImageFormat::Bmp);

    visual_cx.write_to_clipboard(ClipboardItem {
        entries: vec![
            ClipboardEntry::String(ClipboardString::new("https://example.com/shot".to_string())),
            ClipboardEntry::Image(Image::from_bytes(ImageFormat::Bmp, clipboard_bmp)),
        ],
    });

    visual_cx.dispatch_action(EditPaste);

    assert!(
        pump_until(visual_cx, |vcx| {
            composer.read_with(vcx, |c, _| c.attachments_len()) == 1
        })
        .await,
        "BMP clipboard image must transcode and attach"
    );
    assert!(errors.lock().is_empty(), "BMP paste must not emit errors");
    assert_eq!(composer.read_with(visual_cx, |c, cx| c.draft_text(cx)), "");
    assert!(visual_cx.debug_bounds("composer-att-thumb:0").is_some());

    // 2. Multi-entry clipboard (ExternalPaths + preview Image + String, like PixPin or Finder)
    //    must attach ExternalPaths exclusively without duplicating the preview or pasting text.
    let preview_bmp = make_solid_image_bytes(3, 3, [90, 80, 70, 255], RasterImageFormat::Bmp);

    visual_cx.write_to_clipboard(ClipboardItem {
        entries: vec![
            ClipboardEntry::String(ClipboardString::new("shot.png".to_string())),
            ClipboardEntry::Image(Image::from_bytes(ImageFormat::Bmp, preview_bmp)),
            ClipboardEntry::ExternalPaths(ExternalPaths(
                vec![
                    png_a.clone(),
                    bmp_file.clone(),
                    svg_file.clone(),
                    rust_file.clone(),
                    sub_dir.clone(),
                ]
                .into(),
            )),
        ],
    });

    visual_cx.dispatch_action(EditPaste);

    assert!(
        pump_until(visual_cx, |vcx| {
            composer.read_with(vcx, |c, _| c.attachments_len()) == 3
                && composer.read_with(vcx, |c, _| c.references().len()) == 3
        })
        .await,
        "ExternalPaths paste must attach raster images and file/dir references without duplicating preview"
    );
    assert!(errors.lock().is_empty(), "mixed file paste must not error");
    assert_eq!(composer.read_with(visual_cx, |c, cx| c.draft_text(cx)), "");
    assert!(visual_cx.debug_bounds("composer-ref-chip:0").is_some());

    let refs = composer.read_with(visual_cx, |c, _| c.references().to_vec());

    assert!(
        refs.iter().any(
            |r| r.relative_path == "diagram.svg" && r.reference_type == FileReferenceType::File
        )
    );
    assert!(
        refs.iter()
            .any(|r| r.relative_path == "notes.rs" && r.reference_type == FileReferenceType::File)
    );
    assert!(
        refs.iter()
            .any(|r| r.relative_path == "docs_dir"
                && r.reference_type == FileReferenceType::Directory)
    );

    // 3. Plain text paste still inserts into the textarea normally.
    visual_cx.write_to_clipboard(ClipboardItem::new_string(
        "inspect pasted files".to_string(),
    ));

    visual_cx.dispatch_action(EditPaste);
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "inspect pasted files"
    );

    // 4. Exceeding the 5-image limit reports once while still attaching non-image files in the batch.
    let extra_file = project_dir.path().join("extra.rs");

    fs::write(&extra_file, "pub fn extra() {}\n").unwrap();

    let mut overflow_paths = Vec::new();

    for i in 0..4u8 {
        let p = project_dir.path().join(format!("extra_{i}.png"));

        fs::write(
            &p,
            make_solid_image_bytes(4, 4, [i * 50, 15, 25, 255], RasterImageFormat::Png),
        )
        .unwrap();

        overflow_paths.push(p);
    }

    overflow_paths.push(extra_file);

    visual_cx.write_to_clipboard(ClipboardItem {
        entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
            overflow_paths.into(),
        ))],
    });

    visual_cx.dispatch_action(EditPaste);

    assert!(
        pump_until(visual_cx, |vcx| {
            composer.read_with(vcx, |c, _| c.attachments_len()) == 5
                && composer.read_with(vcx, |c, _| c.references().len()) == 4
        })
        .await,
        "batch paste must cap at 5 images and still attach trailing non-image files"
    );
    assert_eq!(
        errors.lock().len(),
        1,
        "overflow batch must emit the 5-image limit error once"
    );

    // 5. Clearing the draft while async attachment work is in flight discards stale results.
    let stale_img = project_dir.path().join("stale.png");
    let stale_rs = project_dir.path().join("stale.rs");

    fs::write(
        &stale_img,
        make_solid_image_bytes(4, 4, [11, 22, 33, 255], RasterImageFormat::Png),
    )
    .unwrap();

    fs::write(&stale_rs, "pub fn stale() {}\n").unwrap();

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.clear_draft(window, cx);
        composer.attach_paths_for_test(vec![stale_img, stale_rs], cx);
        composer.clear_draft(window, cx);
    });

    for _ in 0..20 {
        visual_cx.run_until_parked();

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.attachments_len()),
        0,
        "stale async image from cleared draft must not attach"
    );
    assert!(
        composer.read_with(visual_cx, |c, _| c.references().is_empty()),
        "stale async file ref from cleared draft must not attach"
    );
}

#[gpui::test]
async fn antigravity_live_resume_and_working_turn_do_not_trigger_false_external_sync_banner(
    cx: &mut TestAppContext,
) {
    use nmd_chat::external_sessions::{
        LOCAL_WRITE_SUPPRESSION_MS, inspect_chat_external_sync, read_file_watermark,
    };
    use nmd_protocol::chat::ExternalImportMeta;
    use nmd_protocol::workspace::{ExternalChatSource, ExternalChatSyncState};
    use nmd_storage::records::ChatRecordPatch;

    init_test_app(cx);

    struct ResumeWriteAntigravityClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        log_path: PathBuf,
        resume_writes: Arc<AtomicUsize>,
        turn_release: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    }

    impl TestAgentClient for ResumeWriteAntigravityClient {
        fn start_chat(
            &self,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            Box::pin(async {
                Ok(ChatSessionStart {
                    external_chat_id: ExternalChatId::from("ag-live-sync-1"),
                    config_options: Vec::new(),
                    commands: Vec::new(),
                })
            })
        }

        fn load_chat(
            &self,
            external_chat_id: ExternalChatId,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            let log_path = self.log_path.clone();
            let resume_writes = Arc::clone(&self.resume_writes);

            Box::pin(async move {
                let count = resume_writes.fetch_add(1, Ordering::SeqCst) + 1;
                let pad = "r".repeat(2048);

                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(&log_path)
                    .expect("open ag transcript during resume");

                writeln!(
                    file,
                    "{{\"step_index\":{},\"source\":\"SYSTEM\",\"type\":\"SYSTEM_MESSAGE\",\"content\":\"resume-{count}-{pad}\"}}",
                    10 + count
                )
                .expect("append resume notice");

                Ok(ChatSessionStart {
                    external_chat_id,
                    config_options: Vec::new(),
                    commands: Vec::new(),
                })
            })
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let log_path = self.log_path.clone();
            let tx = self.events_tx.clone();
            let turn_release = Arc::clone(&self.turn_release);

            Box::pin(async move {
                let (release_tx, release_rx) = oneshot::channel();

                *turn_release.lock() = Some(release_tx);

                let pad = "w".repeat(2200);

                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(&log_path)
                    .expect("open ag transcript during working turn");

                writeln!(
                    file,
                    "{{\"step_index\":50,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"content\":\"working-{pad}\"}}"
                )
                .expect("append working turn output");

                let _ = tx.send(ClientEvent::AssistantTextDelta {
                    delta: "Working on task...".to_string(),
                });

                let _ = release_rx.await;

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    let data_dir = TempDir::new().expect("data dir");
    let workspace_dir = data_dir.path().join("ag-sync-repo");

    let logs_dir = data_dir
        .path()
        .join("brain")
        .join("ag-live-sync-1")
        .join(".system_generated")
        .join("logs");

    fs::create_dir_all(&workspace_dir).expect("workspace dir");
    fs::create_dir_all(&logs_dir).expect("logs dir");

    let log_path = logs_dir.join("transcript_full.jsonl");

    fs::write(
        &log_path,
        "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-08T10:00:00Z\",\"content\":\"<USER_REQUEST>\\nHello\\n</USER_REQUEST>\"}\n",
    )
    .expect("seed ag transcript");

    let initial_watermark = read_file_watermark(&log_path).expect("initial watermark");
    let resume_writes = Arc::new(AtomicUsize::new(0));
    let turn_release: Arc<Mutex<Option<oneshot::Sender<()>>>> = Arc::new(Mutex::new(None));
    let log_path_for_factory = log_path.clone();
    let resume_writes_for_factory = Arc::clone(&resume_writes);
    let turn_release_for_factory = Arc::clone(&turn_release);

    let bridge = AppRuntime::open_in_memory_with_factory(
        data_dir.path(),
        Some(simple_client_factory(move |events_tx| {
            ResumeWriteAntigravityClient {
                events_tx,
                log_path: log_path_for_factory.clone(),
                resume_writes: Arc::clone(&resume_writes_for_factory),
                turn_release: Arc::clone(&turn_release_for_factory),
            }
        })),
    )
    .expect("open runtime bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| v.state().read(cx).runtime_ready())
        })
        .await,
        "runtime must boot"
    );

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ag_provider_id = store
        .read_with(visual_cx, |s, _| {
            s.providers()
                .iter()
                .find(|p| p.ty() == ProviderType::Antigravity)
                .map(|p| p.id.clone())
        })
        .expect("builtin antigravity provider");

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                workspace_dir.to_string_lossy().to_string(),
                Some("AG Sync Repo".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let imported_chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                Some(ag_provider_id.clone()),
                Some("Imported Antigravity".to_string()),
                cx,
            )
            .expect("create chat")
    });

    let chat_id = imported_chat.chat_id.clone();

    store.update(visual_cx, |store, _| {
        store.ensure_chat_persisted(&chat_id);
    });

    // Seed the chat record as an up-to-date imported Antigravity session.
    {
        let db = bridge.db_for_test();
        let seed_chat_id = chat_id.clone();
        let ws_path_seed = workspace_dir.to_string_lossy().to_string();
        let log_path_seed = log_path.to_string_lossy().to_string();

        db.write(move |db| {
            let mut record = db.read().get_chat(&seed_chat_id)?.expect("chat record");

            record.external_chat_id = ExternalChatId::from("ag-live-sync-1");

            record.backend_meta.external_import = Some(ExternalImportMeta {
                source: ExternalChatSource::Antigravity,
                imported_at_ms: now_ms(),
                source_cwd: Some(ws_path_seed),
                file_path: Some(log_path_seed),
                synced_mtime_ms: Some(initial_watermark.mtime_ms),
                synced_size_bytes: Some(initial_watermark.size_bytes),
                dismissed_mtime_ms: None,
                dismissed_size_bytes: None,
                last_local_write_at_ms: None,
            });

            db.upsert_chat(&record)
        })
        .await
        .unwrap();
    }

    // 0. With default monitoring off, resuming performs zero watermark disk sync or banner checks.
    assert!(!store.read_with(visual_cx, |s, _| {
        s.preferences().monitor_external_session_changes
    }));

    store.update(visual_cx, |store, cx| {
        store.hibernate_chat(&chat_id, cx);
    });

    assert!(
        pump_until(visual_cx, |_| !bridge.is_chat_live(&chat_id)).await,
        "chat must hibernate before off-mode resume"
    );

    store.update(visual_cx, |store, cx| {
        store.resume_chat(&chat_id, cx);
    });

    assert!(
        pump_until(visual_cx, |_| {
            resume_writes.load(Ordering::SeqCst) >= 1 && bridge.is_chat_live(&chat_id)
        })
        .await,
        "off-mode resume must attach live client"
    );

    let read_id = chat_id.clone();

    let off_mode_record = bridge
        .db_for_test()
        .read(move |db| db.get_chat(&read_id))
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        off_mode_record
            .backend_meta
            .external_import
            .as_ref()
            .and_then(|meta| meta.synced_size_bytes),
        Some(initial_watermark.size_bytes),
        "with monitoring off, resume must not spend I/O refreshing synced watermark"
    );

    // Enabling monitoring live baselines the active chat without a false banner.
    store.update(visual_cx, |store, cx| {
        store.set_monitor_external_session_changes(true, cx);
    });

    for _ in 0..20 {
        visual_cx.run_until_parked();

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    assert!(
        visual_cx.debug_bounds("external-sync-banner").is_none(),
        "enabling monitoring on an already live chat must baseline it without false banner"
    );

    // 1. Resume/warm up the imported Antigravity chat with monitoring enabled: resume_chat appends
    //    +2 KB to disk. Switching windows back must NOT trigger the external changes banner, and
    //    the synced watermark in SQLite must match disk even well past the suppression window.
    let resumes_before_monitored = resume_writes.load(Ordering::SeqCst);

    store.update(visual_cx, |store, cx| {
        store.hibernate_chat(&chat_id, cx);
    });

    assert!(
        pump_until(visual_cx, |_| !bridge.is_chat_live(&chat_id)).await,
        "chat must hibernate before resume"
    );

    store.update(visual_cx, |store, cx| {
        store.resume_chat(&chat_id, cx);
    });

    assert!(
        pump_until(visual_cx, |_| {
            resume_writes.load(Ordering::SeqCst) > resumes_before_monitored
                && bridge.is_chat_live(&chat_id)
        })
        .await,
        "resuming imported Antigravity chat must run resume_chat and attach live client"
    );

    let ws_view = view.read_with(visual_cx, |v, _| v.workspace_view().clone());

    ws_view.update(visual_cx, |ws, cx| {
        ws.set_window_active(false, cx);
        ws.set_window_active(true, cx);
        ws.trigger_external_sync_check_for_test(cx);
    });

    for _ in 0..20 {
        visual_cx.run_until_parked();

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    assert!(
        visual_cx.debug_bounds("external-sync-banner").is_none(),
        "resume-induced disk write must not surface external-sync-banner on window focus"
    );

    let read_id = chat_id.clone();

    let post_resume_record = bridge
        .db_for_test()
        .read(move |db| db.get_chat(&read_id))
        .await
        .unwrap()
        .unwrap();

    let far_future_status = inspect_chat_external_sync(
        &post_resume_record,
        now_ms().saturating_add(LOCAL_WRITE_SUPPRESSION_MS + 60_000),
    );

    assert_eq!(
        far_future_status.status,
        ExternalChatSyncState::UpToDate,
        "resume must advance persisted synced watermark so future checks stay UpToDate"
    );

    // 2. Active working turn writes +2.2 KB while user switches windows back.
    //    Even with an expired DB last_local_write_at_ms, live working state must suppress banner.
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Run long check", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |_| turn_release.lock().is_some()).await,
        "working turn must be in flight after writing to transcript_full.jsonl"
    );

    // Expire SQLite last_local_write_at_ms to prove live ActiveChat busy state alone suppresses it.
    {
        let db = bridge.db_for_test();
        let write_id = chat_id.clone();

        db.write(move |db| {
            let mut rec = db.read().get_chat(&write_id)?.expect("chat record");

            if let Some(meta) = rec.backend_meta.external_import.as_mut() {
                meta.last_local_write_at_ms = Some(1);
            }

            db.update_chat(
                &write_id,
                &ChatRecordPatch {
                    backend_meta: Some(rec.backend_meta),
                    ..ChatRecordPatch::default()
                },
            )?;

            Ok(())
        })
        .await
        .unwrap();
    }

    ws_view.update(visual_cx, |ws, cx| {
        ws.trigger_external_sync_check_for_test(cx);
    });

    for _ in 0..20 {
        visual_cx.run_until_parked();

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    assert!(
        visual_cx.debug_bounds("external-sync-banner").is_none(),
        "working turn writing to transcript must not show external-sync-banner"
    );

    if let Some(tx) = turn_release.lock().take() {
        let _ = tx.send(());
    }

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.chats()
                    .iter()
                    .find(|c| c.chat_id == chat_id)
                    .is_some_and(|c| c.phase == ChatPhase::Ready)
            })
        })
        .await,
        "turn must settle cleanly to Ready"
    );

    // 3. Genuine offline external modification BEFORE resume must NOT be swallowed by resume_chat.
    store.update(visual_cx, |store, cx| {
        store.hibernate_chat(&chat_id, cx);
    });

    assert!(
        pump_until(visual_cx, |_| !bridge.is_chat_live(&chat_id)).await,
        "chat must hibernate before offline external edit"
    );

    {
        let db = bridge.db_for_test();
        let write_id = chat_id.clone();

        db.write(move |db| {
            let mut rec = db.read().get_chat(&write_id)?.expect("chat record");

            if let Some(meta) = rec.backend_meta.external_import.as_mut() {
                meta.last_local_write_at_ms = Some(1);
            }

            db.update_chat(
                &write_id,
                &ChatRecordPatch {
                    backend_meta: Some(rec.backend_meta),
                    ..ChatRecordPatch::default()
                },
            )?;

            Ok(())
        })
        .await
        .unwrap();
    }

    {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&log_path)
            .expect("open ag transcript for genuine external edit");

        writeln!(
            file,
            "{{\"step_index\":99,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-08T11:30:00Z\",\"content\":\"<USER_REQUEST>\\nExternal CLI prompt\\n</USER_REQUEST>\"}}"
        )
        .expect("append external prompt");
    }

    let resumes_before = resume_writes.load(Ordering::SeqCst);

    store.update(visual_cx, |store, cx| {
        store.resume_chat(&chat_id, cx);
    });

    assert!(
        pump_until(visual_cx, |_| {
            resume_writes.load(Ordering::SeqCst) > resumes_before && bridge.is_chat_live(&chat_id)
        })
        .await,
        "resumed chat must finish startup"
    );

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("external-sync-banner").is_some()
        })
        .await,
        "genuine offline external edit prior to resume must still surface external-sync-banner"
    );

    // 4. Clicking Reload re-hydrates and re-resumes (which writes +2 KB again) without re-triggering banner.
    click_debug_no_park(visual_cx, "external-sync-reload-btn");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("external-sync-banner").is_none()
        })
        .await,
        "reloading live Antigravity chat must keep external-sync-banner hidden after post-reload resume"
    );
}

#[gpui::test]
async fn harness_title_update_refreshes_topbar_and_sidebar_and_manual_rename_locks_title(
    cx: &mut TestAppContext,
) {
    struct AutoTitleClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        turn_count: AtomicUsize,
        renamed_titles: Arc<Mutex<Vec<String>>>,
    }

    impl TestAgentClient for AutoTitleClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let events_tx = self.events_tx.clone();
            let turn = self.turn_count.fetch_add(1, Ordering::SeqCst);

            Box::pin(async move {
                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("Reply {turn}"),
                });

                let next_title = if turn == 0 {
                    "Refactor Auth Middleware"
                } else {
                    "Harness Late Override"
                };

                let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
                    title: Some(next_title.to_string()),
                    updated_at_ms: None,
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn rename_session(
            &self,
            _external_chat_id: ExternalChatId,
            title: String,
        ) -> BoxFuture<'_, ()> {
            let renamed = Arc::clone(&self.renamed_titles);

            Box::pin(async move {
                renamed.lock().push(title);
            })
        }
    }

    let data_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = data_dir.path().join("title-sync-repo");

    fs::create_dir_all(&workspace_dir).expect("workspace dir");

    let renamed_titles = Arc::new(Mutex::new(Vec::new()));
    let renamed_for_factory = Arc::clone(&renamed_titles);

    let bridge = AppRuntime::open_in_memory_with_factory(
        data_dir.path(),
        Some(simple_client_factory(move |events_tx| AutoTitleClient {
            events_tx,
            turn_count: AtomicUsize::new(0),
            renamed_titles: Arc::clone(&renamed_for_factory),
        })),
    )
    .expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                workspace_dir.to_string_lossy().to_string(),
                Some("Title Sync Repo".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("create new chat")
    });

    let chat_id = chat.chat_id.clone();

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.topbar_slice().chat_title),
        Some(String::new())
    );

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    // Send first prompt; the harness emits SessionInfoUpdated and topbar + sidebar must update.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Refactor auth middleware", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.topbar_slice().chat_title.as_deref() == Some("Refactor Auth Middleware")
            })
        })
        .await,
        "topbar chat title must update from empty untitled state after harness emits SessionInfoUpdated"
    );

    let sidebar_title = store.read_with(visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|c| c.chat_id == chat_id)
            .map(|c| c.title.clone())
    });

    assert_eq!(sidebar_title.as_deref(), Some("Refactor Auth Middleware"));

    // Manual rename sets custom_title and syncs rename_session to the live client.
    store.update(visual_cx, |store, cx| {
        store
            .rename_chat(&chat_id, Some("My Pinned Tab"), cx)
            .expect("manual rename");
    });

    assert!(
        pump_until(visual_cx, |_| {
            renamed_titles.lock().as_slice() == ["My Pinned Tab"]
        })
        .await,
        "manual rename must forward rename_session to the live harness client"
    );

    // Second turn emits another SessionInfoUpdated, updating `title` without overwriting `custom_title`.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Follow-up question", window, cx);
        composer.submit_current(window, cx);
    });

    let mut title_updated = false;

    for _ in 0..80 {
        visual_cx.run_until_parked();

        let check_id = chat_id.clone();

        if bridge
            .db_for_test()
            .read(move |db| db.get_chat(&check_id))
            .await
            .ok()
            .flatten()
            .is_some_and(|rec| {
                rec.title == "Harness Late Override"
                    && rec.custom_title.as_deref() == Some("My Pinned Tab")
            })
        {
            title_updated = true;

            break;
        }

        let real_yield = visual_cx.update(|_window, cx| {
            Tokio::spawn(cx, async {
                sleep(Duration::from_millis(12)).await;
            })
        });

        let _ = real_yield.await;
    }

    assert!(
        title_updated,
        "locked chat must keep updating the orthogonal harness title column in SQLite"
    );

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.topbar_slice().chat_title),
        Some("My Pinned Tab".to_string())
    );

    // Clearing custom_title unlocks the chat, restores the latest harness title, and syncs it.
    store.update(visual_cx, |store, cx| {
        store
            .rename_chat(&chat_id, None, cx)
            .expect("clear custom title");
    });

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.topbar_slice().chat_title),
        Some("Harness Late Override".to_string())
    );

    assert!(
        pump_until(visual_cx, |_| {
            renamed_titles.lock().as_slice() == ["My Pinned Tab", "Harness Late Override"]
        })
        .await,
        "clearing custom_title must sync the restored auto title back to the live harness client"
    );
}

#[test]
fn relative_time_refresh_delay_tracks_bucket_rollovers() {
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
async fn chat_tab_updated_at_tracks_user_messages_and_agent_replies_across_turns(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let dir = TempDir::new().expect("temp dir");
    let bridge = AppRuntime::open_in_memory(dir.path()).expect("open in-memory db");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("Recency".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Dynamic Timestamp".to_string()),
                cx,
            )
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat pane mounted")
    });

    let base_ts = chat.updated_at_ms;
    let t_user_1 = base_ts + 120_000;
    let t_reply_1 = base_ts + 125_000;
    let t_turn_1 = base_ts + 130_000;
    let t_user_2 = base_ts + 600_000;
    let t_reply_2 = base_ts + 605_000;
    let t_turn_2 = base_ts + 620_000;

    let read_sidebar_updated_at = |cx: &mut VisualTestContext| {
        store.read_with(cx, |s, _| {
            s.sidebar_slice()
                .chats
                .into_iter()
                .find(|entry| entry.chat_id == chat.chat_id)
                .expect("chat present in sidebar slice")
                .updated_at_ms
        })
    };

    // Turn 1: user message -> assistant reply -> settled turn.
    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 0,
                to_revision: 1,
                ops: vec![
                    ViewOp::SpliceItems {
                        from_index: 0,
                        delete_count: 0,
                        items: vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
                            id: TranscriptItemId::from("u-1"),
                            turn: 1,
                            text: "First prompt".to_string(),
                            attachments: Vec::new(),
                            references: None,
                            created_at_ms: t_user_1,
                        }))],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::ActiveTurnStartedAtMs(Some(t_user_1)),
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
                    },
                ],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert_eq!(read_sidebar_updated_at(visual_cx), t_user_1);

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 1,
                to_revision: 2,
                ops: vec![
                    ViewOp::SpliceItems {
                        from_index: 1,
                        delete_count: 0,
                        items: vec![
                            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                                id: TranscriptItemId::from("a-1"),
                                turn: 1,
                                text: "First reply".to_string(),
                                images: None,
                                async_questions: None,
                                streaming: false,
                                created_at_ms: t_reply_1,
                            })),
                            TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                                id: TranscriptItemId::from("ts-1"),
                                turn: 1,
                                status: TurnOutcome::Completed,
                                started_at_ms: t_user_1,
                                ended_at_ms: t_turn_1,
                                duration_ms: t_turn_1 - t_user_1,
                                plan: None,
                                created_at_ms: t_turn_1,
                            })),
                        ],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::LastModelActivityAtMs(Some(t_turn_1)),
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Ready),
                    },
                ],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert_eq!(read_sidebar_updated_at(visual_cx), t_turn_1);

    // Turn 2: user follow-up -> streaming assistant reply -> settled turn.
    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 2,
                to_revision: 3,
                ops: vec![
                    ViewOp::SpliceItems {
                        from_index: 3,
                        delete_count: 0,
                        items: vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
                            id: TranscriptItemId::from("u-2"),
                            turn: 2,
                            text: "Second prompt".to_string(),
                            attachments: Vec::new(),
                            references: None,
                            created_at_ms: t_user_2,
                        }))],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::ActiveTurnStartedAtMs(Some(t_user_2)),
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
                    },
                ],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert_eq!(read_sidebar_updated_at(visual_cx), t_user_2);

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 3,
                to_revision: 4,
                ops: vec![ViewOp::SpliceItems {
                    from_index: 4,
                    delete_count: 0,
                    items: vec![TranscriptItem::AssistantMessage(Box::new(
                        AssistantMessageItem {
                            id: TranscriptItemId::from("a-2"),
                            turn: 2,
                            text: "Streaming".to_string(),
                            images: None,
                            async_questions: None,
                            streaming: true,
                            created_at_ms: t_reply_2,
                        },
                    ))],
                }],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert_eq!(read_sidebar_updated_at(visual_cx), t_reply_2);

    let sidebar_before_stream = view.read_with(visual_cx, |v, cx| v.sidebar_render_count(cx));

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 4,
                to_revision: 5,
                ops: vec![ViewOp::AppendText {
                    item_id: TranscriptItemId::from("a-2"),
                    delta: " chunk".to_string(),
                }],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    let sidebar_after_stream = view.read_with(visual_cx, |v, cx| v.sidebar_render_count(cx));

    assert_eq!(
        sidebar_after_stream, sidebar_before_stream,
        "streaming AppendText chunks must not redraw SidebarView"
    );

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 5,
                to_revision: 6,
                ops: vec![
                    ViewOp::SetStreaming {
                        item_id: TranscriptItemId::from("a-2"),
                        streaming: false,
                    },
                    ViewOp::SpliceItems {
                        from_index: 5,
                        delete_count: 0,
                        items: vec![TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                            id: TranscriptItemId::from("ts-2"),
                            turn: 2,
                            status: TurnOutcome::Completed,
                            started_at_ms: t_user_2,
                            ended_at_ms: t_turn_2,
                            duration_ms: t_turn_2 - t_user_2,
                            plan: None,
                            created_at_ms: t_turn_2,
                        }))],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::LastModelActivityAtMs(Some(t_turn_2)),
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Ready),
                    },
                ],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert_eq!(read_sidebar_updated_at(visual_cx), t_turn_2);

    // Relative-time timer refreshes SidebarView when the bucket boundary arrives.
    let sidebar_before_tick = view.read_with(visual_cx, |v, cx| v.sidebar_render_count(cx));

    visual_cx
        .background_executor
        .advance_clock(Duration::from_secs(65));

    visual_cx.run_until_parked();

    let sidebar_after_tick = view.read_with(visual_cx, |v, cx| v.sidebar_render_count(cx));

    assert!(
        sidebar_after_tick > sidebar_before_tick,
        "SidebarView must redraw when the relative-time bucket rollover timer fires"
    );
}

#[gpui::test]
async fn sidebar_tabs_omit_active_time_for_terminals_empty_chats_and_resets(
    cx: &mut TestAppContext,
) {
    use nmd_storage::records::ChatRecordPatch;

    use crate::app_state::TerminalRuntimeState;

    init_test_app(cx);

    let dir = TempDir::new().expect("temp dir");
    let bridge = AppRuntime::open_in_memory(dir.path()).expect("open in-memory db");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("Tab Timestamps".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let empty_chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Fresh Chat".to_string()),
                cx,
            )
            .expect("create empty chat")
    });

    let term = store.update(visual_cx, |store, cx| {
        let created = store
            .create_terminal_tab(Some(ws.id.clone()), None, Some("Shell".to_string()), cx)
            .expect("create terminal tab");

        store.set_terminal_runtime_state(
            &created.id,
            TerminalRuntimeState::Running,
            None,
            None,
            cx,
        );

        created
    });

    // Switch back to the empty chat so both rows are idle in the sidebar.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&empty_chat.chat_id, cx);
    });

    visual_cx.run_until_parked();

    let empty_time_selector: &'static str =
        Box::leak(format!("chat-row-time:{}", empty_chat.chat_id.as_str()).into_boxed_str());

    let term_status_selector: &'static str =
        Box::leak(format!("terminal-row-status:{}", term.id.as_str()).into_boxed_str());

    assert_eq!(
        empty_chat.last_activity_at_ms, None,
        "new empty chat must start without a last-activity timestamp"
    );
    assert!(
        visual_cx.debug_bounds(empty_time_selector).is_none(),
        "new empty chat tab must not render an active timestamp"
    );
    assert!(
        visual_cx.debug_bounds(term_status_selector).is_none(),
        "idle terminal tab must not render a relative active timestamp"
    );

    // Metadata edits (rename / pin) on an empty chat must not synthesize an active timestamp.
    store.update(visual_cx, |store, cx| {
        store
            .rename_chat(&empty_chat.chat_id, Some("Renamed Empty"), cx)
            .expect("rename empty chat");

        store
            .set_chat_pinned(&empty_chat.chat_id, true, cx)
            .expect("pin empty chat");
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds(empty_time_selector).is_none(),
        "renaming or pinning an empty chat must keep active timestamp hidden"
    );

    // Without any active chat timestamp, advancing the clock must not wake SidebarView.
    let sidebar_before_idle_tick = view.read_with(visual_cx, |v, cx| v.sidebar_render_count(cx));

    visual_cx
        .background_executor
        .advance_clock(Duration::from_secs(65));

    visual_cx.run_until_parked();

    assert_eq!(
        view.read_with(visual_cx, |v, cx| v.sidebar_render_count(cx)),
        sidebar_before_idle_tick,
        "empty chats and terminal tabs must not schedule relative-time refresh redraws"
    );

    // Once user input is recorded and persisted, the chat tab displays its active timestamp.
    let active_ts = empty_chat.updated_at_ms + 1_000;

    store.update(visual_cx, |store, _| {
        store.ensure_chat_persisted(&empty_chat.chat_id);
    });

    bridge
        .db_for_test()
        .write({
            let chat_id = empty_chat.chat_id.clone();

            move |db| {
                db.update_chat(
                    &chat_id,
                    &ChatRecordPatch {
                        updated_at_ms: Some(active_ts),
                        last_activity_at_ms: FieldPatch::Set(active_ts),
                        ..ChatRecordPatch::default()
                    },
                )?;

                Ok(())
            }
        })
        .await
        .expect("persist chat activity timestamp");

    store.update(visual_cx, |store, cx| {
        store.sync_chat_updated_at(&empty_chat.chat_id, active_ts, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds(empty_time_selector).is_some(),
        "chat tab with user input must render its relative active timestamp"
    );

    // Startup rehydration must preserve persisted last_activity_at_ms directly from `chats`.
    let second_empty = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Still Empty".to_string()),
                cx,
            )
            .expect("create second empty chat")
    });

    visual_cx.run_until_parked();

    let rehydrated = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate shell state");

    let rehydrated_active = rehydrated
        .chats
        .iter()
        .find(|record| record.chat_id == empty_chat.chat_id)
        .expect("active chat present in rehydrated rows");

    assert_eq!(
        rehydrated_active.last_activity_at_ms,
        Some(active_ts),
        "active chat must preserve persisted last_activity_at_ms across restart"
    );
    assert!(
        rehydrated
            .chats
            .iter()
            .all(|record| record.chat_id != second_empty.chat_id),
        "newly created empty chat must stay unpersisted in SQLite across restart"
    );

    // Switch back to the active chat, then reset via `/clear` and `/new`.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&empty_chat.chat_id, cx);
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/clear", window, cx);
        composer.submit_current(window, cx);
    });

    visual_cx.run_until_parked();

    let after_clear_id = store
        .read_with(visual_cx, |s, _| s.active_chat_id().cloned())
        .expect("active chat after /clear");

    assert_ne!(after_clear_id, empty_chat.chat_id);
    assert_eq!(
        store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|c| c.chat_id == after_clear_id)
                .and_then(|c| c.last_activity_at_ms)
        }),
        None,
        "/clear must clear the tab's last-activity timestamp"
    );

    let after_clear_time_selector: &'static str =
        Box::leak(format!("chat-row-time:{}", after_clear_id.as_str()).into_boxed_str());

    assert!(
        visual_cx.debug_bounds(after_clear_time_selector).is_none(),
        "/clear must hide the active timestamp on the reset chat tab"
    );

    // Give the reset chat activity again, then run `/new` and verify active time is cleared again.
    store.update(visual_cx, |store, cx| {
        store.sync_chat_updated_at(&after_clear_id, active_ts + 5_000, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds(after_clear_time_selector).is_some(),
        "reset chat must show active timestamp again once new input arrives"
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/new", window, cx);
        composer.submit_current(window, cx);
    });

    visual_cx.run_until_parked();

    let after_new_id = store
        .read_with(visual_cx, |s, _| s.active_chat_id().cloned())
        .expect("active chat after /new");

    assert_ne!(after_new_id, after_clear_id);
    assert_eq!(
        store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|c| c.chat_id == after_new_id)
                .and_then(|c| c.last_activity_at_ms)
        }),
        None,
        "/new must clear the tab's last-activity timestamp"
    );

    let after_new_time_selector: &'static str =
        Box::leak(format!("chat-row-time:{}", after_new_id.as_str()).into_boxed_str());

    assert!(
        visual_cx.debug_bounds(after_new_time_selector).is_none(),
        "/new must hide the active timestamp on the reset chat tab"
    );
}

#[gpui::test]
async fn clicking_composer_send_and_stop_buttons_preserve_focus_and_sibling_caches(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace("/tmp/click-repo".to_string(), Some("Click".to_string()), cx)
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Click Chat".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let input_focus = composer.read_with(visual_cx, |c, cx| c.input_focus_handle(cx));

    visual_cx.update(|window, cx| {
        window.focus(&input_focus, cx);

        composer.update(cx, |composer, cx| {
            composer.set_draft_text("Hello click", window, cx);
        });
    });

    visual_cx.run_until_parked();

    let send_bounds = visual_cx
        .debug_bounds("composer-send-btn")
        .expect("composer-send-btn rendered");

    visual_cx.simulate_mouse_move(send_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    let is_input_focused =
        |vcx: &mut VisualTestContext| vcx.update(|window, _| input_focus.is_focused(window));

    let read_counts = |vcx: &mut VisualTestContext| {
        view.read_with(vcx, |v, cx| {
            let ws_view = v.workspace_view().read(cx);

            let chat_view = ws_view
                .active_chat_view()
                .expect("active chat pane mounted");

            (
                v.topbar_render_count(cx),
                v.sidebar_render_count(cx),
                chat_view.read(cx).render_count(),
                ws_view.composer_view().read(cx).render_count(),
                ws_view.status_bar().read(cx).render_count(),
            )
        })
    };

    assert!(is_input_focused(visual_cx));

    let (topbar_0, sidebar_0, chat_0, composer_0, status_0) = read_counts(visual_cx);

    visual_cx.simulate_mouse_down(send_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        is_input_focused(visual_cx),
        "MouseDown on Send must not steal focus from the composer input"
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text_for_test(cx)),
        "Hello click",
        "Send must trigger on MouseUp, not MouseDown"
    );

    let (topbar_1, sidebar_1, chat_1, composer_1, status_1) = read_counts(visual_cx);

    assert_eq!(
        topbar_1, topbar_0,
        "MouseDown on Send must keep TopbarView cached"
    );
    assert_eq!(
        sidebar_1, sidebar_0,
        "MouseDown on Send must keep SidebarView cached"
    );
    assert_eq!(
        chat_1, chat_0,
        "MouseDown on Send must keep ChatView cached"
    );
    assert_eq!(
        status_1, status_0,
        "MouseDown on Send must keep StatusBar cached"
    );
    assert!(
        composer_1 > composer_0,
        "MouseDown on Send should redraw ComposerView for active feedback"
    );

    visual_cx.simulate_mouse_up(send_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        is_input_focused(visual_cx),
        "MouseUp on Send must keep focus on the composer input"
    );

    let (topbar_2, _sidebar_2, _chat_2, composer_2, status_2) = read_counts(visual_cx);

    assert_eq!(
        topbar_2, topbar_0,
        "MouseUp on Send must keep TopbarView cached"
    );
    assert_eq!(
        status_2, status_0,
        "MouseUp on Send must keep StatusBar cached"
    );
    assert!(
        composer_2 > composer_1,
        "MouseUp on Send should redraw ComposerView to clear active state"
    );

    // Allow the Send click's background pre-trust check to settle before isolating Stop clicks.
    bridge.flush_db().await;
    visual_cx.run_until_parked();

    visual_cx.update(|window, cx| {
        composer.update(cx, |composer, cx| {
            composer.clear_draft(window, cx);
        });
    });

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat pane mounted")
    });

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 0,
                to_revision: 1,
                ops: vec![ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
                }],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    let stop_bounds = visual_cx
        .debug_bounds("composer-stop-btn")
        .expect("composer-stop-btn rendered");

    visual_cx.simulate_mouse_move(stop_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    let (topbar_s0, sidebar_s0, chat_s0, composer_s0, status_s0) = read_counts(visual_cx);

    visual_cx.simulate_mouse_down(stop_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        is_input_focused(visual_cx),
        "MouseDown on Stop must not steal focus from the composer input"
    );

    let (topbar_s1, sidebar_s1, chat_s1, composer_s1, status_s1) = read_counts(visual_cx);

    assert_eq!(
        topbar_s1, topbar_s0,
        "MouseDown on Stop must keep TopbarView cached"
    );
    assert_eq!(
        sidebar_s1, sidebar_s0,
        "MouseDown on Stop must keep SidebarView cached"
    );
    assert_eq!(
        chat_s1, chat_s0,
        "MouseDown on Stop must keep ChatView cached"
    );
    assert_eq!(
        status_s1, status_s0,
        "MouseDown on Stop must keep StatusBar cached"
    );
    assert!(
        composer_s1 > composer_s0,
        "MouseDown on Stop should redraw ComposerView for active feedback"
    );

    visual_cx.simulate_mouse_up(stop_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        is_input_focused(visual_cx),
        "MouseUp on Stop must keep focus on the composer input"
    );

    let (topbar_s2, sidebar_s2, _chat_s2, composer_s2, status_s2) = read_counts(visual_cx);

    assert_eq!(
        topbar_s2, topbar_s0,
        "MouseUp on Stop must keep TopbarView cached"
    );
    assert_eq!(
        sidebar_s2, sidebar_s0,
        "MouseUp on Stop must keep SidebarView cached"
    );
    assert_eq!(
        status_s2, status_s0,
        "MouseUp on Stop must keep StatusBar cached"
    );
    assert!(
        composer_s2 > composer_s1,
        "MouseUp on Stop should redraw ComposerView to clear active state"
    );
}

#[gpui::test]
async fn sidebar_workspace_collapse_animates_smoothly_and_isolates_sibling_panes(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/anim-ws".to_string(),
                Some("Anim Workspace".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("First Chat".to_string()),
                cx,
            )
            .expect("create first chat");

        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Second Chat".to_string()),
                cx,
            )
            .expect("create second chat");

        ws
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let input_focus = composer.read_with(visual_cx, |c, cx| c.input_focus_handle(cx));

    visual_cx.update(|window, cx| {
        window.focus(&input_focus, cx);
    });

    visual_cx.run_until_parked();

    let header_sel: &'static str =
        Box::leak(format!("ws-header:{}", ws.id.as_str()).into_boxed_str());

    let reveal_sel: &'static str =
        Box::leak(format!("ws-body-reveal:{}", ws.id.as_str()).into_boxed_str());

    let header_bounds = visual_cx
        .debug_bounds(header_sel)
        .expect("workspace header rendered");

    let open_height = f32::from(
        visual_cx
            .debug_bounds(reveal_sel)
            .expect("workspace body reveal rendered")
            .size
            .height,
    );

    assert!(
        open_height > 50.0,
        "expanded workspace body should hold two chat rows, got {open_height}"
    );

    visual_cx.simulate_mouse_move(header_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    let read_sibling_counts = |vcx: &mut VisualTestContext| {
        view.read_with(vcx, |v, cx| {
            let ws_view = v.workspace_view().read(cx);

            let chat_view = ws_view
                .active_chat_view()
                .expect("active chat pane mounted");

            (
                v.topbar_render_count(cx),
                chat_view.read(cx).render_count(),
                ws_view.composer_view().read(cx).render_count(),
                ws_view.status_bar().read(cx).render_count(),
            )
        })
    };

    let siblings_before = read_sibling_counts(visual_cx);

    visual_cx.simulate_click(header_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        store.read_with(visual_cx, |s, _| s.is_workspace_collapsed(&ws.id)),
        "workspace collapsed flag must flip immediately on click"
    );
    assert!(
        visual_cx.update(|window, _| input_focus.is_focused(window)),
        "clicking workspace header must not steal focus from the composer input"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(45));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let mid_collapse_height = f32::from(
        visual_cx
            .debug_bounds(reveal_sel)
            .expect("workspace body remains mounted during collapse transition")
            .size
            .height,
    );

    assert!(
        mid_collapse_height > 0.5 && mid_collapse_height < open_height - 1.0,
        "workspace body should animate smoothly during collapse, got {mid_collapse_height} vs {open_height}"
    );

    for _ in 0..6 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(35));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    assert!(
        visual_cx.debug_bounds(reveal_sel).is_none(),
        "collapsed workspace body must unmount after EXIT_DURATION"
    );
    assert_eq!(
        read_sibling_counts(visual_cx),
        siblings_before,
        "sidebar workspace collapse animation must not redraw sibling cached panes"
    );

    // Expanding programmatically via AppState animates the workspace back to full height.
    store.update(visual_cx, |store, cx| {
        store.toggle_workspace_collapsed(&ws.id, cx);
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(45));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let mid_expand_height = f32::from(
        visual_cx
            .debug_bounds(reveal_sel)
            .expect("workspace body mounted during expand transition")
            .size
            .height,
    );

    assert!(
        mid_expand_height > 0.5 && mid_expand_height < open_height - 1.0,
        "workspace body should animate smoothly during expand, got {mid_expand_height} vs {open_height}"
    );

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(35));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    let settled_height = f32::from(
        visual_cx
            .debug_bounds(reveal_sel)
            .expect("workspace body settled open")
            .size
            .height,
    );

    assert!(
        (settled_height - open_height).abs() < 1.0,
        "expanded workspace body must settle back to {open_height}, got {settled_height}"
    );

    // Under reduce_motion, collapse unmounts immediately without waiting for exit timers.
    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));

    store.update(visual_cx, |store, cx| {
        store.toggle_workspace_collapsed(&ws.id, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds(reveal_sel).is_none(),
        "reduce_motion collapse must unmount immediately"
    );
}

#[gpui::test]
async fn terminal_settings_profiles_scroll_does_not_scroll_outer_dialog(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays, settings_dialog) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.state().clone(),
            main_view.overlays().clone(),
            main_view.settings_dialog().clone(),
        )
    });

    let profiles: Vec<TerminalProfile> = (0..16)
        .map(|idx| TerminalProfile {
            id: TerminalProfileId::from(format!("profile-{idx}")),
            name: format!("Shell Profile {idx}"),
            command: "/bin/sh".to_string(),
            args: Vec::new(),
            starting_directory: None,
            env: BTreeMap::new(),
            icon: TerminalProfileIcon::Terminal,
            hidden: false,
            source: TerminalProfileSource::Detected,
            color_scheme_id: None,
        })
        .collect();

    store.update(visual_cx, |store, cx| {
        store.set_detected_terminal_profiles(profiles, cx);
    });

    overlays.update(visual_cx, |o, cx| o.open_settings(cx));

    settings_dialog.update(visual_cx, |dialog, cx| {
        dialog.set_section_for_test(SettingsSection::Terminal, cx);
    });

    visual_cx.run_until_parked();

    let terminal_panel =
        settings_dialog.read_with(visual_cx, |d, _| d.terminal_panel_for_test().clone());

    let rail_bounds = visual_cx
        .debug_bounds("terminal-profiles-rail-scroll")
        .expect("terminal-profiles-rail-scroll rendered");

    let outer_max = settings_dialog.read_with(visual_cx, |d, _| d.scroll_max_y_for_test());
    let rail_max = terminal_panel.read_with(visual_cx, |p, _| p.rail_scroll_max_y_for_test());

    assert!(outer_max > 0.0, "outer settings scroll must overflow");
    assert!(rail_max > 0.0, "profiles rail must overflow");

    let scroll_point = point(rail_bounds.center().x, rail_bounds.top() + px(24.0));

    let wheel_down = |vcx: &mut VisualTestContext, dy: f32| {
        vcx.simulate_event(ScrollEvent {
            position: scroll_point,
            delta: ScrollDelta::Pixels(point(px(0.0), px(dy))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::default(),
        });

        vcx.run_until_parked();
    };

    // Scrolling inside the Profiles rail must scroll only the inner rail, not the outer dialog.
    wheel_down(visual_cx, -40.0);

    let rail_offset_1 =
        terminal_panel.read_with(visual_cx, |p, _| p.rail_scroll_offset_y_for_test());

    let outer_offset_1 = settings_dialog.read_with(visual_cx, |d, _| d.scroll_offset_y_for_test());

    assert!(
        rail_offset_1 < -1.0,
        "profiles rail should scroll down, got {rail_offset_1}"
    );
    assert!(
        outer_offset_1.abs() < 0.5,
        "outer settings dialog must not scroll while profiles rail consumes wheel, got {outer_offset_1}"
    );

    // Reaching the bottom of the Profiles rail still consumes that delta; the next scroll chains.
    wheel_down(visual_cx, -(rail_max + 200.0));

    let outer_offset_at_edge =
        settings_dialog.read_with(visual_cx, |d, _| d.scroll_offset_y_for_test());

    assert!(
        outer_offset_at_edge.abs() < 0.5,
        "outer dialog must remain still on the wheel event that reaches the rail boundary"
    );

    wheel_down(visual_cx, -40.0);

    let outer_offset_after_chain =
        settings_dialog.read_with(visual_cx, |d, _| d.scroll_offset_y_for_test());

    assert!(
        outer_offset_after_chain < -1.0,
        "outer settings dialog should scroll once profiles rail is already at bottom, got {outer_offset_after_chain}"
    );
}

#[gpui::test]
async fn sidebar_add_workspace_button_fades_in_and_out_on_header_hover(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());
    let sidebar = view.read_with(visual_cx, |v, _| v.sidebar().clone());

    let header_bounds = visual_cx
        .debug_bounds("sidebar-workspaces-header")
        .expect("workspaces section header rendered");

    // Resting state: button is hidden and schedules no idle frames.
    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_none(),
        "add workspace button must be hidden at rest"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "hidden add workspace button must not schedule idle animation frames"
    );

    // Hovering the header mounts the button and drives a fade-in spring animation.
    visual_cx.simulate_mouse_move(header_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_some(),
        "hovering Workspaces header must reveal the add workspace button"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(32));

    let fade_in_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        fade_in_frames > 0,
        "hovering Workspaces header must animate the add workspace button fade-in"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "settled hovered add workspace button must not schedule idle frames"
    );

    // Leaving the header keeps the button mounted while fading out, then unmounts cleanly.
    visual_cx.simulate_mouse_move(point(px(640.0), px(280.0)), None, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(32));

    let fade_out_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        fade_out_frames > 0,
        "leaving Workspaces header must animate the add workspace button fade-out"
    );
    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_some(),
        "add workspace button should remain mounted mid fade-out"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_none(),
        "add workspace button must unmount once fade-out settles"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "settled hidden add workspace button must not schedule idle frames"
    );

    // MouseExitEvent while hovering the header also fades the button out cleanly.
    visual_cx.simulate_mouse_move(header_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let add_btn_bounds = visual_cx
        .debug_bounds("sidebar-add-workspace")
        .expect("add workspace button visible while hovered");

    // Moving directly onto the `+` button keeps it visible and clickable.
    visual_cx.simulate_mouse_move(add_btn_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_some(),
        "hovering directly over add workspace button must keep it visible"
    );

    visual_cx.simulate_click(add_btn_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        overlays.read_with(visual_cx, |o, _| o.is_add_workspace_open()),
        "clicking hovered add workspace button must open Add Workspace dialog"
    );

    overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));

    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(50));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_move(header_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("sidebar-add-workspace").is_some());

    visual_cx.simulate_event(MouseExitEvent {
        position: point(px(-10.0), header_bounds.center().y),
        modifiers: Modifiers::default(),
        pressed_button: None,
    });

    visual_cx.run_until_parked();

    assert!(
        !sidebar.read_with(visual_cx, |s, cx| s.is_workspaces_header_hovered(cx)),
        "MouseExitEvent must clear workspaces_header_hovered"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_none(),
        "window mouse exit must clear Workspaces header hover and hide add workspace button"
    );

    // Re-entering directly onto the header after MouseExitEvent reveals the button again.
    visual_cx.simulate_mouse_move(header_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_some(),
        "re-entering directly onto Workspaces header after MouseExitEvent must reveal add workspace button"
    );

    visual_cx.simulate_mouse_move(point(px(640.0), px(280.0)), None, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("sidebar-add-workspace").is_none());

    // Under reduce_motion, hovering and unhovering snap immediately with zero animation frames.
    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));

    visual_cx.simulate_mouse_move(header_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("sidebar-add-workspace").is_some());
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "reduce_motion must snap add workspace button fade-in without frames"
    );

    visual_cx.simulate_mouse_move(point(px(640.0), px(280.0)), None, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_none(),
        "reduce_motion must snap add workspace button fade-out immediately"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "reduce_motion must snap add workspace button fade-out without frames"
    );
}

#[gpui::test]
async fn remote_settings_pair_ios_button_stays_within_card_bounds(cx: &mut TestAppContext) {
    use nmd_base::id::DeviceId;
    use nmd_remote_core::protocol::{
        RemoteHostStatus, RemoteRelayConfigSummary, RemoteRelayStatus,
    };

    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (overlays, settings_dialog) = view.read_with(visual_cx, |v, _| {
        (v.overlays().clone(), v.settings_dialog().clone())
    });

    overlays.update(visual_cx, |o, cx| o.open_settings(cx));

    let remote_panel = settings_dialog.update(visual_cx, |dialog, cx| {
        dialog.set_section_for_test(SettingsSection::Remote, cx);

        dialog.remote_panel_for_test().clone()
    });

    remote_panel.update(visual_cx, |panel, cx| {
        panel.set_status_for_test(
            RemoteHostStatus {
                enabled: false,
                host_id: DeviceId::from("HOST-1234-5678"),
                device_name: "Dev Machine".to_string(),
                lan_enabled: true,
                lan_port: 8765,
                lan_announce: true,
                lan_addresses: Vec::new(),
                lan_wt_active: false,
                lan_wt_cert_hashes: Vec::new(),
                lan_wss_urls: Vec::new(),
                web_app_url: None,
                relay: RemoteRelayConfigSummary {
                    status: RemoteRelayStatus::Disabled,
                    url: None,
                    has_access_key: false,
                    last_error: None,
                    fallback_url: None,
                    fallback_status: RemoteRelayStatus::Disabled,
                    fallback_last_error: None,
                },
                paired_devices: Vec::new(),
                active_pairing: None,
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let modal_bounds = visual_cx
        .debug_bounds("modal-card:settings-modal")
        .expect("settings modal card bounds");

    let row_bounds = visual_cx
        .debug_bounds("remote-pair-idle-row")
        .expect("remote-pair-idle-row bounds");

    let button_bounds = visual_cx
        .debug_bounds("remote-show-qr-slot")
        .expect("remote-show-qr-slot bounds");

    assert!(
        row_bounds.right() <= modal_bounds.right() - px(23.0),
        "Pair iOS Device row right {:?} must fit inside modal content right {:?}",
        row_bounds.right(),
        modal_bounds.right() - px(24.0)
    );
    assert!(
        button_bounds.left() >= row_bounds.left(),
        "Show Pairing QR Code button left {:?} must stay inside row left {:?}",
        button_bounds.left(),
        row_bounds.left()
    );
    assert!(
        button_bounds.right() <= row_bounds.right() - px(15.0),
        "Show Pairing QR Code button right {:?} must stay inside row right {:?} with padding",
        button_bounds.right(),
        row_bounds.right()
    );
}

#[gpui::test]
async fn onboarding_fresh_vs_existing_user_hydration(cx: &mut TestAppContext) {
    let fresh_dir = TempDir::new().expect("fresh temp dir");

    let fresh_bridge =
        AppRuntime::open_in_memory(fresh_dir.path()).expect("open fresh in-memory bridge");

    init_test_app(cx);

    let (fresh_view, fresh_visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), fresh_bridge, window, cx)
    });

    fresh_visual_cx.run_until_parked();

    let fresh_store = fresh_view.read_with(fresh_visual_cx, |v, _| v.state().clone());

    assert!(!fresh_store.read_with(fresh_visual_cx, |s, _| s.onboarding_completed()));
    assert!(fresh_store.read_with(fresh_visual_cx, |s, _| {
        s.should_show_onboarding_on_startup()
    }));

    // Pre-populate a workspace before hydrating to simulate an existing user upgrading.
    let existing_dir = TempDir::new().expect("existing temp dir");

    let existing_bridge =
        AppRuntime::open_at(existing_dir.path().to_path_buf()).expect("open existing bridge");

    let ws_root = TempDir::new().expect("ws root");

    existing_bridge.upsert_workspace(&WorkspaceConfig {
        id: WorkspaceId::from("ws-legacy"),
        name: "Legacy".to_string(),
        root_path: ws_root.path().to_string_lossy().into_owned(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    });

    existing_bridge.flush_db().await;

    let existing_bridge =
        AppRuntime::open_at(existing_dir.path().to_path_buf()).expect("reopen seeded bridge");

    let (existing_view, existing_visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), existing_bridge.clone(), window, cx)
    });

    existing_visual_cx.run_until_parked();

    let existing_store = existing_view.read_with(existing_visual_cx, |v, _| v.state().clone());

    assert!(existing_store.read_with(existing_visual_cx, |s, _| s.onboarding_completed()));
    assert!(!existing_store.read_with(existing_visual_cx, |s, _| {
        s.should_show_onboarding_on_startup()
    }));

    // Persisted desktop UI state should also reflect onboarding_completed = true.
    let hydrated_again = existing_bridge
        .rehydrate_state_for_test()
        .await
        .expect("re-hydrate legacy bridge");

    assert!(
        hydrated_again
            .persisted_app_state
            .desktop_ui
            .onboarding_completed
    );
}

#[gpui::test]
async fn onboarding_wizard_commits_harnesses_and_prewarms_models(cx: &mut TestAppContext) {
    use nmd_chat::agent_client::{BoxFuture, ClientEvent, SharedAgentClient};
    use nmd_chat::error::ChatError;
    use nmd_chat::provider_ops::{OnboardingDetectState, OnboardingHarnessCandidate};
    use nmd_chat::runtime::{AgentClientFactory, ClientSpawnRequest};
    use nmd_storage::provider::ProviderOptions;
    use tokio::sync::mpsc;

    struct OnboardingDiscoveryFactory;

    impl AgentClientFactory for OnboardingDiscoveryFactory {
        fn spawn_client(
            &self,
            _request: ClientSpawnRequest,
        ) -> BoxFuture<
            '_,
            Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>,
        > {
            Box::pin(async { Err(ChatError::internal("spawn not used in onboarding test")) })
        }

        fn discover_provider_models(
            &self,
            request: ClientSpawnRequest,
        ) -> BoxFuture<'_, Result<Vec<DiscoveredProviderModel>, ChatError>> {
            Box::pin(async move {
                match request.provider.ty() {
                    ProviderType::Claude => Ok(vec![
                        DiscoveredProviderModel {
                            slug: "claude-sonnet-4".to_string(),
                            name: "Claude Sonnet 4".to_string(),
                            description: None,
                            is_default: Some(true),
                            options: None,
                        },
                        DiscoveredProviderModel {
                            slug: "claude-opus-4".to_string(),
                            name: "Claude Opus 4".to_string(),
                            description: None,
                            is_default: None,
                            options: None,
                        },
                    ]),
                    ProviderType::Acp => Ok(vec![DiscoveredProviderModel {
                        slug: "gemini-2.5-pro".to_string(),
                        name: "Gemini 2.5 Pro".to_string(),
                        description: None,
                        is_default: Some(true),
                        options: None,
                    }]),
                    ProviderType::Codex => {
                        Err(ChatError::auth_required("Codex account is not signed in."))
                    }
                    _ => Ok(Vec::new()),
                }
            })
        }
    }

    let temp_dir = TempDir::new().expect("temp data dir");
    let factory: Arc<dyn AgentClientFactory> = Arc::new(OnboardingDiscoveryFactory);

    let bridge = AppRuntime::open_in_memory_with_factory(temp_dir.path(), Some(factory))
        .expect("open in-memory bridge with onboarding factory");

    bridge.set_onboarding_candidates_override(Some(vec![
        OnboardingHarnessCandidate {
            existing_provider_id: Some(ProviderId::from("antigravity")),
            acp_preset_id: None,
            name: "Antigravity".to_string(),
            icon: "antigravity".to_string(),
            ty: ProviderType::Antigravity,
            is_builtin: true,
            detect_state: OnboardingDetectState::NotFound,
            resolved_path: None,
            version: None,
            currently_enabled: Some(true),
        },
        OnboardingHarnessCandidate {
            existing_provider_id: Some(ProviderId::from("claude")),
            acp_preset_id: None,
            name: "Claude Code".to_string(),
            icon: "claudecode".to_string(),
            ty: ProviderType::Claude,
            is_builtin: true,
            detect_state: OnboardingDetectState::Installed,
            resolved_path: Some("/usr/local/bin/claude".to_string()),
            version: Some("2.1.0".to_string()),
            currently_enabled: Some(true),
        },
        OnboardingHarnessCandidate {
            existing_provider_id: Some(ProviderId::from("codex")),
            acp_preset_id: None,
            name: "Codex".to_string(),
            icon: "codex".to_string(),
            ty: ProviderType::Codex,
            is_builtin: true,
            detect_state: OnboardingDetectState::Installed,
            resolved_path: Some("/usr/local/bin/codex".to_string()),
            version: Some("0.9.0".to_string()),
            currently_enabled: Some(true),
        },
        OnboardingHarnessCandidate {
            existing_provider_id: Some(ProviderId::from("dsh")),
            acp_preset_id: None,
            name: "DeepSeek".to_string(),
            icon: "deepseek".to_string(),
            ty: ProviderType::Dsh,
            is_builtin: true,
            detect_state: OnboardingDetectState::AvailableViaPackageRunner {
                runner: "npx".to_string(),
            },
            resolved_path: Some("/usr/local/bin/npx".to_string()),
            version: Some("0.2.2-rc.5".to_string()),
            currently_enabled: Some(true),
        },
        OnboardingHarnessCandidate {
            existing_provider_id: None,
            acp_preset_id: Some("gemini-cli"),
            name: "Gemini CLI".to_string(),
            icon: "gemini-cli".to_string(),
            ty: ProviderType::Acp,
            is_builtin: false,
            detect_state: OnboardingDetectState::Installed,
            resolved_path: Some("/usr/local/bin/gemini".to_string()),
            version: Some("0.3.1".to_string()),
            currently_enabled: None,
        },
    ]));

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (store, overlays, onboarding) = view.read_with(visual_cx, |v, _| {
        (
            v.state().clone(),
            v.overlays().clone(),
            v.onboarding_dialog().clone(),
        )
    });

    // Wait for async ChatRuntime boot so refresh_provider_models executes immediately.
    pump_until(visual_cx, |visual_cx| {
        store.read_with(visual_cx, |s, _| s.runtime_ready())
    })
    .await;

    assert!(store.read_with(visual_cx, |s, _| s.runtime_ready()));

    overlays.update(visual_cx, |o, cx| {
        o.open_onboarding(super::onboarding_dialog::OnboardingMode::FirstLaunch, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("modal-card:onboarding-modal")
            .is_some(),
        "onboarding modal should render centered card"
    );

    assert_eq!(
        onboarding.read_with(visual_cx, |d, _| d.current_step()),
        super::onboarding_dialog::OnboardingStep::Appearance
    );
    assert!(!onboarding.read_with(visual_cx, |d, _| d.is_scanning()));

    // Verify default toggles: detected built-in & ACP presets ON; NotFound & npx-only DSH OFF.
    assert_eq!(
        onboarding.read_with(visual_cx, |d, _| d.row_enabled_for_test("existing:claude")),
        Some(true)
    );
    assert_eq!(
        onboarding.read_with(visual_cx, |d, _| d.row_enabled_for_test("existing:codex")),
        Some(true)
    );
    assert_eq!(
        onboarding.read_with(visual_cx, |d, _| d
            .row_enabled_for_test("preset:gemini-cli")),
        Some(true)
    );
    assert_eq!(
        onboarding.read_with(visual_cx, |d, _| d.row_enabled_for_test("existing:dsh")),
        Some(false)
    );
    assert_eq!(
        onboarding.read_with(visual_cx, |d, _| d
            .row_enabled_for_test("existing:antigravity")),
        Some(false)
    );

    // Step 1 -> Step 2, exercise toggle & default selection, then commit -> Step 3.
    onboarding.update(visual_cx, |d, cx| {
        d.advance_to_harnesses_for_test(cx);
        d.toggle_row_for_test("existing:codex", false, cx);
        d.toggle_row_for_test("existing:codex", true, cx);
        d.set_default_row_for_test("existing:claude", cx);
    });

    visual_cx.run_until_parked();

    // Verify Step 2 scroll viewport does not overlap the footer buttons.
    let step2_scroll = visual_cx
        .debug_bounds("onboarding-scroll-viewport")
        .expect("step 2 scroll viewport bounds");

    let step2_footer = visual_cx
        .debug_bounds("onboarding-footer")
        .expect("step 2 footer bounds");

    assert!(
        step2_scroll.bottom() <= step2_footer.top(),
        "Step 2 scroll viewport bottom {:?} must not overlap footer top {:?}",
        step2_scroll.bottom(),
        step2_footer.top()
    );

    onboarding.update(visual_cx, |d, cx| {
        d.commit_harnesses_and_advance_for_test(cx);
    });

    for _ in 0..80 {
        visual_cx.run_until_parked();

        let claude_ready = store.read_with(visual_cx, |s, _| {
            !s.provider_models(&ProviderId::from("claude")).is_empty()
                && !s.is_provider_models_refreshing(&ProviderId::from("claude"))
        });

        let gemini_ready = store.read_with(visual_cx, |s, _| {
            s.providers()
                .iter()
                .find(|p| {
                    matches!(
                        &p.options,
                        ProviderOptions::Acp(opts) if opts.preset.as_deref() == Some("gemini-cli")
                    )
                })
                .is_some_and(|p| {
                    !s.provider_models(&p.id).is_empty() && !s.is_provider_models_refreshing(&p.id)
                })
        });

        let codex_settled = store.read_with(visual_cx, |s, _| {
            !s.is_provider_models_refreshing(&ProviderId::from("codex"))
        });

        if claude_ready && gemini_ready && codex_settled {
            break;
        }

        let wait = visual_cx.update(|_window, cx| {
            Tokio::spawn(cx, async {
                sleep(Duration::from_millis(10)).await;
            })
        });

        let _ = wait.await;
    }

    // Back -> Next again must remain idempotent and not duplicate the newly created ACP provider.
    onboarding.update(visual_cx, |d, cx| {
        d.advance_to_harnesses_for_test(cx);
        d.commit_harnesses_and_advance_for_test(cx);
    });

    visual_cx.run_until_parked();

    // Verify Step 3 shows no model pre-warming UI, keeps the Add Workspace card fully visible,
    // and never overlaps the footer even after adding a workspace.
    assert!(
        visual_cx
            .debug_bounds("onboarding-model-row:claude")
            .is_none(),
        "model pre-warming must run silently without rendering status rows in Step 3"
    );

    let step3_ws_dir = TempDir::new().expect("step3 ws dir");

    let step3_ws_id = store.update(visual_cx, |s, cx| {
        s.add_workspace(step3_ws_dir.path().to_string_lossy().into_owned(), None, cx)
            .expect("add workspace on step 3")
            .id
    });

    visual_cx.run_until_parked();

    let step3_scroll = visual_cx
        .debug_bounds("onboarding-scroll-viewport")
        .expect("step 3 scroll viewport bounds");

    let step3_footer = visual_cx
        .debug_bounds("onboarding-footer")
        .expect("step 3 footer bounds");

    let step3_ws_card = visual_cx
        .debug_bounds("onboarding-workspace-card")
        .expect("step 3 workspace card bounds");

    assert!(
        step3_scroll.bottom() <= step3_footer.top(),
        "Step 3 scroll viewport bottom {:?} must not overlap footer top {:?}",
        step3_scroll.bottom(),
        step3_footer.top()
    );
    assert!(
        step3_ws_card.bottom() <= step3_scroll.bottom(),
        "Step 3 workspace card bottom {:?} must fit completely inside scroll viewport bottom {:?}",
        step3_ws_card.bottom(),
        step3_scroll.bottom()
    );

    let _ = store.update(visual_cx, |s, cx| s.delete_workspace(&step3_ws_id, cx));

    visual_cx.run_until_parked();

    let (claude_enabled, antigravity_enabled, dsh_enabled, default_id, gemini_ids, claude_models) =
        store.read_with(visual_cx, |s, _| {
            let gemini_ids: Vec<ProviderId> = s
                .providers()
                .iter()
                .filter(|p| {
                    matches!(
                        &p.options,
                        ProviderOptions::Acp(opts) if opts.preset.as_deref() == Some("gemini-cli")
                    )
                })
                .map(|p| p.id.clone())
                .collect();

            (
                s.provider_by_id(&ProviderId::from("claude"))
                    .is_some_and(|p| p.enabled),
                s.provider_by_id(&ProviderId::from("antigravity"))
                    .is_some_and(|p| p.enabled),
                s.provider_by_id(&ProviderId::from("dsh"))
                    .is_some_and(|p| p.enabled),
                s.default_provider_id().clone(),
                gemini_ids,
                s.provider_models(&ProviderId::from("claude")).to_vec(),
            )
        });

    assert!(claude_enabled);
    assert!(!antigravity_enabled);
    assert!(!dsh_enabled);
    assert_eq!(default_id, ProviderId::from("claude"));
    assert_eq!(gemini_ids.len(), 1, "gemini-cli ACP preset created once");
    assert_eq!(claude_models.len(), 2);

    let gemini_models =
        store.read_with(visual_cx, |s, _| s.provider_models(&gemini_ids[0]).to_vec());

    assert_eq!(gemini_models.len(), 1);
    assert_eq!(gemini_models[0].slug, "gemini-2.5-pro");

    // Verify caches were persisted to SQLite.
    let persisted_claude = bridge
        .provider_discovered_models(&ProviderId::from("claude"))
        .await;

    let persisted_gemini = bridge.provider_discovered_models(&gemini_ids[0]).await;

    assert_eq!(persisted_claude.len(), 2);
    assert_eq!(persisted_gemini.len(), 1);

    // Finish onboarding, create a workspace + chat, and verify composer immediately receives models.
    onboarding.update(visual_cx, |d, cx| {
        d.finish_for_test(cx);
    });

    visual_cx.run_until_parked();

    assert!(store.read_with(visual_cx, |s, _| s.onboarding_completed()));
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_onboarding_open()));

    let ws_dir = TempDir::new().expect("ws dir");

    let ws_id = store.update(visual_cx, |s, cx| {
        let ws = s
            .add_workspace(ws_dir.path().to_string_lossy().into_owned(), None, cx)
            .expect("add workspace");

        s.create_chat(
            Some(ws.id.clone()),
            Some(ProviderId::from("claude")),
            None,
            cx,
        )
        .expect("create claude chat");

        ws.id
    });

    assert!(store.read_with(visual_cx, |s, _| {
        s.workspaces().iter().any(|w| w.id == ws_id)
    }));

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let model_choices_count = composer.read_with(visual_cx, |c, _| {
        c.session_config_options()
            .iter()
            .find(|opt| opt.id == "model")
            .map(|opt| opt.options.len())
            .unwrap_or(0)
    });

    assert_eq!(
        model_choices_count, 2,
        "first chat should immediately expose pre-warmed models instead of a disabled picker"
    );
}

#[gpui::test]
async fn onboarding_skip_marks_completed_and_composer_tracks_refreshing(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    bridge.set_onboarding_candidates_override(Some(Vec::new()));

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays, onboarding) = view.read_with(visual_cx, |v, _| {
        (
            v.state().clone(),
            v.overlays().clone(),
            v.onboarding_dialog().clone(),
        )
    });

    overlays.update(visual_cx, |o, cx| {
        o.open_onboarding(super::onboarding_dialog::OnboardingMode::FirstLaunch, cx);
    });

    visual_cx.run_until_parked();

    onboarding.update(visual_cx, |d, cx| {
        d.skip_for_test(cx);
    });

    visual_cx.run_until_parked();

    assert!(store.read_with(visual_cx, |s, _| s.onboarding_completed()));
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_onboarding_open()));

    // Verify refreshing_model_providers propagates live into ComposerSessionState.
    let ws_dir = TempDir::new().expect("ws dir");

    store.update(visual_cx, |s, cx| {
        let ws = s
            .add_workspace(ws_dir.path().to_string_lossy().into_owned(), None, cx)
            .expect("add workspace");

        s.create_chat(Some(ws.id), Some(ProviderId::from("claude")), None, cx)
            .expect("create claude chat");

        s.set_provider_models_refreshing(ProviderId::from("claude"), true, cx);
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    assert!(composer.read_with(visual_cx, |c, _| c.is_models_refreshing_for_test()));

    store.update(visual_cx, |s, cx| {
        s.set_provider_models_refreshing(ProviderId::from("claude"), false, cx);
    });

    visual_cx.run_until_parked();

    assert!(!composer.read_with(visual_cx, |c, _| c.is_models_refreshing_for_test()));
}

#[gpui::test]
async fn provider_settings_custom_api_endpoint_and_key_persist_encrypted_and_clear(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (overlays, settings_dialog) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.overlays().clone(),
            main_view.settings_dialog().clone(),
        )
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });

    let panel = settings_dialog.update(visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::Providers, cx);

        dlg.providers_panel_for_test().clone()
    });

    visual_cx.run_until_parked();

    // Select Codex provider and configure Custom API endpoint + Custom API key.
    let codex_id = ProviderId::from("codex");

    panel.update(visual_cx, |panel, cx| {
        panel.select_provider_for_test(codex_id.clone(), cx);
    });

    visual_cx.run_until_parked();

    visual_cx.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.set_api_endpoint_input_for_test("https://custom-codex.example/v1", window, cx);
            panel.set_api_key_input_for_test("sk-custom-codex-secret", window, cx);
        });
    });

    visual_cx.run_until_parked();

    // Switch to another provider to trigger auto-save flush.
    panel.update(visual_cx, |panel, cx| {
        panel.select_provider_for_test(ProviderId::from("claude"), cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                main_view
                    .state()
                    .read(cx)
                    .provider_by_id(&codex_id)
                    .is_some_and(|p| {
                        p.options.custom_api_endpoint() == "https://custom-codex.example/v1"
                    })
            })
        })
        .await,
        "switching provider should persist custom API endpoint"
    );

    let saved_codex = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .provider_by_id(&codex_id)
            .cloned()
            .expect("codex present")
    });

    assert_eq!(
        saved_codex.options.custom_api_endpoint(),
        "https://custom-codex.example/v1"
    );

    let saved_api = saved_codex
        .options
        .custom_api()
        .expect("custom_api persisted");

    assert!(
        saved_api.plaintext_key().is_none(),
        "plaintext custom API key must be redacted in client store"
    );
    assert!(saved_api.is_redacted());

    // Return to Codex, edit unrelated field (binary path), and verify saved API key stays redacted.
    panel.update(visual_cx, |panel, cx| {
        panel.select_provider_for_test(codex_id.clone(), cx);
    });

    visual_cx.run_until_parked();

    visual_cx.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.set_binary_path_input_for_test("codex-custom", window, cx);
        });
    });

    visual_cx.run_until_parked();

    overlays.update(visual_cx, |overlays, cx| {
        overlays.dismiss_dialogs(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                matches!(
                    main_view
                        .state()
                        .read(cx)
                        .provider_by_id(&codex_id)
                        .map(|p| &p.options),
                    Some(ProviderOptions::Codex(opts)) if opts.binary_path == "codex-custom"
                )
            })
        })
        .await,
        "dismissing settings dialog should flush binary_path edit"
    );

    let codex_after_edit = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .provider_by_id(&codex_id)
            .cloned()
            .expect("codex present")
    });

    assert_eq!(
        codex_after_edit.options.custom_api_endpoint(),
        "https://custom-codex.example/v1"
    );
    assert!(
        codex_after_edit
            .options
            .custom_api()
            .is_some_and(ProviderApiConfig::is_redacted),
        "unrelated text edit must preserve encrypted custom API key"
    );
}

#[gpui::test]
async fn provider_settings_protocol_override_persists_and_shows_fallback_warning_banner(
    cx: &mut TestAppContext,
) {
    use nmd_protocol::provider::ProviderApiProtocol;

    use crate::app_state::ProviderModelNotice;

    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (overlays, settings_dialog, store) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.overlays().clone(),
            main_view.settings_dialog().clone(),
            main_view.state().clone(),
        )
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });

    let panel = settings_dialog.update(visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::Providers, cx);

        dlg.providers_panel_for_test().clone()
    });

    visual_cx.run_until_parked();

    let codex_id = ProviderId::from("codex");

    panel.update(visual_cx, |panel, cx| {
        panel.select_provider_for_test(codex_id.clone(), cx);
    });

    visual_cx.run_until_parked();

    visual_cx.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.set_api_endpoint_input_for_test("https://anthropic-proxy.example", window, cx);
            panel.set_api_protocol_for_test(Some(ProviderApiProtocol::Anthropic), cx);
        });
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |store, _| {
                store.provider_by_id(&codex_id).is_some_and(|p| {
                    p.options.custom_api_protocol() == Some(ProviderApiProtocol::Anthropic)
                        && p.options.custom_api_endpoint() == "https://anthropic-proxy.example"
                })
            })
        })
        .await,
        "protocol override and endpoint should persist in store"
    );

    // Setting a fallback notice surfaces the warning banner inside the Models section without
    // bumping data_revision, settings_revision, or providers_revision.
    let (data_rev_before, settings_rev_before, providers_rev_before) =
        store.read_with(visual_cx, |store, _| {
            (
                store.data_revision(),
                store.settings_revision(),
                store.providers_revision(),
            )
        });

    store.update(visual_cx, |store, cx| {
        store.set_provider_model_notice(
            codex_id.clone(),
            Some(ProviderModelNotice::FallbackWarning("HTTP 404".to_string())),
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |store, _| (
            store.data_revision(),
            store.settings_revision(),
            store.providers_revision()
        )),
        (data_rev_before, settings_rev_before, providers_rev_before),
        "updating a model discovery notice must stay isolated from data/settings/providers revisions"
    );

    assert!(
        visual_cx
            .debug_bounds("provider-models-fallback-warning")
            .is_some(),
        "fallback warning banner should render when endpoint model fetch falls back to CLI"
    );

    // Clearing the notice removes the banner.
    store.update(visual_cx, |store, cx| {
        store.set_provider_model_notice(codex_id.clone(), None, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("provider-models-fallback-warning")
            .is_none(),
        "clearing fallback warning should hide the banner"
    );
}

#[gpui::test]
async fn live_composer_mouse_click_model_switch_updates_backend_and_turn_after_provider_switch(
    cx: &mut TestAppContext,
) {
    struct LiveModelTrackingClient {
        current_model: Arc<Mutex<String>>,
        current_effort: Arc<Mutex<String>>,
        prompt_models: Arc<Mutex<Vec<String>>>,
        config_calls: Arc<Mutex<Vec<(String, String)>>>,
        models: Vec<ConfigSelectOption>,
    }

    impl LiveModelTrackingClient {
        fn build_options(&self) -> Vec<ChatConfigOption> {
            vec![
                ChatConfigOption::select(
                    "mode",
                    "Mode",
                    "auto",
                    vec![ConfigSelectOption::new("auto", "Auto")],
                ),
                ChatConfigOption::select(
                    "model",
                    "Model",
                    self.current_model.lock().clone(),
                    self.models.clone(),
                ),
                ChatConfigOption::select(
                    "thought_level",
                    "Effort",
                    self.current_effort.lock().clone(),
                    vec![
                        ConfigSelectOption::new("low", "Low"),
                        ConfigSelectOption::new("high", "High"),
                    ],
                ),
            ]
        }
    }

    impl TestAgentClient for LiveModelTrackingClient {
        fn start_chat(
            &self,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            let options = self.build_options();

            Box::pin(async move {
                Ok(ChatSessionStart {
                    external_chat_id: ExternalChatId::from("codex-thread-1"),
                    config_options: options,
                    commands: Vec::new(),
                })
            })
        }

        fn load_chat(
            &self,
            _id: ExternalChatId,
            cwd: String,
            additional_dirs: Vec<String>,
            mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            self.start_chat(cwd, additional_dirs, mcp_servers)
        }

        fn fork_chat(
            &self,
            _source_external_chat_id: ExternalChatId,
            cwd: String,
            additional_dirs: Vec<String>,
            mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            self.start_chat(cwd, additional_dirs, mcp_servers)
        }

        fn send_prompt(
            &self,
            _id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let active_model = self.current_model.lock().clone();

            self.prompt_models.lock().push(active_model);

            Box::pin(async {
                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn set_config_option(
            &self,
            _id: ExternalChatId,
            config_id: String,
            value: String,
        ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
            self.config_calls
                .lock()
                .push((config_id.clone(), value.clone()));

            if config_id == "model" {
                *self.current_model.lock() = value;
            } else if config_id == "thought_level" {
                *self.current_effort.lock() = value;
            }

            let options = self.build_options();

            Box::pin(async move { Ok(options) })
        }
    }

    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");

    let seven_models: Vec<ConfigSelectOption> = (1..=7)
        .map(|i| {
            ConfigSelectOption::new(format!("model-{i}"), format!("Model {i}"))
                .with_description(format!("Description {i}"))
        })
        .collect();

    let current_model = Arc::new(Mutex::new("model-1".to_string()));
    let current_effort = Arc::new(Mutex::new("high".to_string()));
    let prompt_models = Arc::new(Mutex::new(Vec::new()));
    let config_calls = Arc::new(Mutex::new(Vec::new()));
    let spawn_envs = Arc::new(Mutex::new(Vec::new()));

    let cm = Arc::clone(&current_model);
    let ce = Arc::clone(&current_effort);
    let pm = Arc::clone(&prompt_models);
    let cc = Arc::clone(&config_calls);
    let se = Arc::clone(&spawn_envs);

    let factory = fn_client_factory(move |request| {
        se.lock().push(request.env_overrides.clone());

        let (_tx, rx) = mpsc::unbounded_channel();

        let client: SharedAgentClient = Arc::new(LiveModelTrackingClient {
            current_model: Arc::clone(&cm),
            current_effort: Arc::clone(&ce),
            prompt_models: Arc::clone(&pm),
            config_calls: Arc::clone(&cc),
            models: seven_models.clone(),
        });

        Ok((client, rx))
    });

    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("open runtime with factory");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    assert!(
        pump_until(visual_cx, |_| bridge.chat_runtime().is_some()).await,
        "runtime must initialize"
    );

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    // Configure Custom API endpoint & key on Codex, create chat on default Antigravity,
    // then switch the dormant chat to Codex before starting the harness.
    let (save_codex_task, chat_id) = store.update(visual_cx, |s, cx| {
        let mut codex = s
            .provider_by_id(&ProviderId::from("codex"))
            .cloned()
            .expect("codex provider");

        codex
            .options
            .set_custom_api(Some(ProviderApiConfig::with_plaintext_key(
                "https://gw.example/v1",
                "sk-gw-live",
            )));

        let save_task = s.save_provider(codex, cx);

        let ws = s
            .add_workspace(project_dir.path().to_string_lossy().into_owned(), None, cx)
            .expect("add workspace");

        let chat = s
            .create_chat(Some(ws.id), Some(ProviderId::from("antigravity")), None, cx)
            .expect("create chat");

        (save_task, chat.chat_id)
    });

    save_codex_task.await.expect("save codex");

    visual_cx.run_until_parked();

    store.update(visual_cx, |s, cx| {
        s.switch_chat_provider(&chat_id, &ProviderId::from("codex"), cx)
            .expect("switch dormant chat to codex");
    });

    visual_cx.run_until_parked();

    // Send Turn 1 to start the Codex harness.
    composer.update(visual_cx, |_c, cx| {
        cx.emit(ComposerEvent::SubmitPrompt {
            text: "turn 1".to_string(),
            attachments: Vec::new(),
            references: Vec::new(),
            steer: false,
        });
    });

    assert!(
        pump_until(visual_cx, |_| prompt_models.lock().len() == 1).await,
        "turn 1 must complete"
    );

    assert_eq!(prompt_models.lock().as_slice(), &["model-1".to_string()]);
    assert_eq!(
        spawn_envs
            .lock()
            .first()
            .and_then(|env| env.get("OPENAI_BASE_URL"))
            .map(String::as_str),
        Some("https://gw.example/v1"),
        "Custom API endpoint must resolve into OPENAI_BASE_URL for Codex"
    );
    assert_eq!(
        spawn_envs
            .lock()
            .first()
            .and_then(|env| env.get("OPENAI_API_KEY"))
            .map(String::as_str),
        Some("sk-gw-live"),
        "Custom API key must resolve into OPENAI_API_KEY for Codex"
    );

    // Open the live model picker (>5 models -> search bar + scrollable list + effort footer)
    // and mouse-click `model-2`.
    click_debug(visual_cx, "composer-model-select");

    assert!(visual_cx.debug_bounds("composer-model-search").is_some());

    click_debug_no_park(visual_cx, "composer-model-opt:model-2");

    assert!(
        pump_until(visual_cx, |vcx| {
            composer.read_with(vcx, |c, _| {
                c.session_config_options()
                    .iter()
                    .find(|opt| opt.id == "model")
                    .map(|opt| opt.current_value.as_str())
                    == Some("model-2")
            })
        })
        .await,
        "mouse-clicking model-2 in live scrollable picker must update composer"
    );

    assert!(
        config_calls
            .lock()
            .iter()
            .any(|(id, val)| id == "model" && val == "model-2"),
        "backend client must receive set_config_option(model, model-2)"
    );

    // Send Turn 2 and verify the backend runs on model-2 (not old model-1).
    composer.update(visual_cx, |_c, cx| {
        cx.emit(ComposerEvent::SubmitPrompt {
            text: "turn 2".to_string(),
            attachments: Vec::new(),
            references: Vec::new(),
            steer: false,
        });
    });

    assert!(
        pump_until(visual_cx, |_| prompt_models.lock().len() == 2).await,
        "turn 2 must complete"
    );

    assert_eq!(
        prompt_models.lock().as_slice(),
        &["model-1".to_string(), "model-2".to_string()],
        "turn 2 must execute on the newly selected model-2"
    );
}

#[gpui::test]
async fn question_card_wraps_long_text_and_folds_optional_freeform_inline(cx: &mut TestAppContext) {
    use nmd_chat_core::fold_optional_freeform_fields;

    struct LongQuestionClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        answer_out: Arc<Mutex<Option<QuestionDecision>>>,
    }

    impl TestAgentClient for LongQuestionClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let tx = self.events_tx.clone();
            let answer_out = Arc::clone(&self.answer_out);

            Box::pin(async move {
                let q1_text = "新增的「Chat transcript 字体大小」希望覆盖对话中的哪些区域？（目前用户气泡与助手 Markdown 正文已由「Chat font size」控制，默认 14px，为了测试超长标题在卡片头部是否会自动换行而不会覆盖右侧进度提示或超出卡片边界，这里额外补充一段较长的说明文本）";
                let q2_text = "过程记录中不同层级文字应如何跟随该字号变化？";

                let raw_fields = vec![
                    QuestionField {
                        id: "q1".to_string(),
                        header: Some(q1_text.to_string()),
                        prompt: q1_text.to_string(),
                        input_type: QuestionFieldType::SingleSelect,
                        options: vec![
                            QuestionOption {
                                id: "all".to_string(),
                                label: "(Recommended) 对话流中的所有过程/工具记录（思考过程、工具调用步骤与输入输出、任务清单、后台任务、子代理、产物与 Diff 摘要等，这是一段专门用来验证超长单选选项文本能够在不超出右侧快捷键角标和卡片边框的情况下自动换行的测试文案）".to_string(),
                                description: None,
                                recommended: Some(true),
                            },
                            QuestionOption {
                                id: "workgroup".to_string(),
                                label: "仅 WorkGroup（思考过程文本、Worked for 标题、工具调用行及输入输出框）".to_string(),
                                description: None,
                                recommended: None,
                            },
                        ],
                        required: false,
                        allow_other: false,
                        other_field_id: None,
                        other_placeholder: None,
                        default_value: None,
                        min_length: None,
                        min_items: None,
                        max_items: None,
                    },
                    QuestionField {
                        id: "q1_freeform".to_string(),
                        header: None,
                        prompt: format!("Optional free-form answer to: {q1_text}"),
                        input_type: QuestionFieldType::Text,
                        options: Vec::new(),
                        required: false,
                        allow_other: false,
                        other_field_id: None,
                        other_placeholder: None,
                        default_value: None,
                        min_length: None,
                        min_items: None,
                        max_items: None,
                    },
                    QuestionField {
                        id: "q2".to_string(),
                        header: Some(q2_text.to_string()),
                        prompt: q2_text.to_string(),
                        input_type: QuestionFieldType::SingleSelect,
                        options: vec![QuestionOption {
                            id: "scale".to_string(),
                            label: "按固定差值联动缩放".to_string(),
                            description: None,
                            recommended: Some(true),
                        }],
                        required: false,
                        allow_other: false,
                        other_field_id: None,
                        other_placeholder: None,
                        default_value: None,
                        min_length: None,
                        min_items: None,
                        max_items: None,
                    },
                    QuestionField {
                        id: "q2_freeform".to_string(),
                        header: None,
                        prompt: format!("Optional free-form answer to: {q2_text}"),
                        input_type: QuestionFieldType::Text,
                        options: Vec::new(),
                        required: false,
                        allow_other: false,
                        other_field_id: None,
                        other_placeholder: None,
                        default_value: None,
                        min_length: None,
                        min_items: None,
                        max_items: None,
                    },
                ];

                let questions = fold_optional_freeform_fields(raw_fields);
                let (q_tx, q_rx) = oneshot::channel();

                let _ = tx.send(ClientEvent::QuestionRequested {
                    prompt: QuestionPrompt {
                        question_request_id: "q-wrap-fold-1".to_string(),
                        source: QuestionPromptSource::ElicitationForm,
                        delivery_mode: Default::default(),
                        source_message_id: None,
                        tool_call_id: None,
                        message: Some("The agent has 2 questions.".to_string()),
                        questions,
                        subagent_id: None,
                        subagent_label: None,
                    },
                    responder: q_tx,
                });

                let decision = q_rx.await.unwrap_or(QuestionDecision::Cancelled);

                *answer_out.lock() = Some(decision);

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    init_test_app(cx);

    let dir = TempDir::new().expect("temp data dir");
    let answer_out: Arc<Mutex<Option<QuestionDecision>>> = Arc::new(Mutex::new(None));
    let answer_out_for_factory = Arc::clone(&answer_out);

    let bridge = AppRuntime::open_in_memory_with_factory(
        dir.path(),
        Some(simple_client_factory(move |events_tx| LongQuestionClient {
            events_tx,
            answer_out: Arc::clone(&answer_out_for_factory),
        })),
    )
    .expect("open in-memory bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("Repo".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, Some("Wrap Chat".to_string()), cx)
            .expect("create chat");
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("ask me", window, cx);
        composer.submit_current(window, cx);
    });

    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("question-prompt-card").is_some()
    })
    .await;

    let card_bounds = visual_cx
        .debug_bounds("question-prompt-card")
        .expect("question card bounds");

    let header_title_bounds = visual_cx
        .debug_bounds("question-header-title")
        .expect("question header title bounds");

    let header_right_bounds = visual_cx
        .debug_bounds("question-header-right")
        .expect("question header right bounds");

    let opt_row_bounds = visual_cx
        .debug_bounds("question-opt:q1:all")
        .expect("option 1 row bounds");

    let opt_label_bounds = visual_cx
        .debug_bounds("question-opt-label:q1:all")
        .expect("option 1 label bounds");

    let opt_kbd_bounds = visual_cx
        .debug_bounds("question-opt-kbd:q1:all")
        .expect("option 1 kbd bounds");

    let other_box_bounds = visual_cx
        .debug_bounds("question-other-box")
        .expect("inline optional other box should render at bottom of choices");

    assert!(
        header_title_bounds.right() <= header_right_bounds.left() + px(1.0),
        "Header title must wrap and stay left of header_right (title={header_title_bounds:?}, right={header_right_bounds:?})"
    );
    assert!(
        header_title_bounds.right() <= card_bounds.right() + px(1.0),
        "Header title must not overflow the card right edge"
    );
    assert!(
        opt_label_bounds.right() <= opt_kbd_bounds.left() + px(1.0),
        "Option label must wrap and stay left of shortcut badge (label={opt_label_bounds:?}, kbd={opt_kbd_bounds:?})"
    );
    assert!(
        opt_label_bounds.right() <= opt_row_bounds.right() + px(1.0)
            && opt_row_bounds.right() <= card_bounds.right() + px(1.0),
        "Option label and row must stay within card bounds"
    );
    assert!(
        opt_row_bounds.size.height > px(42.0),
        "Long option label should wrap onto multiple lines instead of clipping (row={opt_row_bounds:?})"
    );
    assert!(
        other_box_bounds.top() > opt_row_bounds.bottom(),
        "Inline optional write-in option should appear below the choice options"
    );

    // Click the inline Optional option box, type a custom answer, and press Enter to advance to Q2 (not a separate Q1 freeform step!).
    visual_cx.simulate_click(other_box_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx.simulate_input("自定义范围");
    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("question-opt:q2:scale").is_some(),
        "Confirming Q1 must advance directly to Q2 (2 total steps, not 4)"
    );

    // Pick Q2 option 1 via shortcut key -> auto-submits the 2-question form.
    visual_cx.simulate_keystrokes("1");
    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(240));

    visual_cx.run_until_parked();

    assert!(
        pump_until(visual_cx, |_| answer_out.lock().is_some()).await,
        "2-question form should submit after answering Q2"
    );

    let mut expected = BTreeMap::new();

    expected.insert(
        "q1_freeform".to_string(),
        Value::String("自定义范围".to_string()),
    );

    expected.insert("q2".to_string(), Value::String("scale".to_string()));

    assert_eq!(
        answer_out.lock().clone(),
        Some(QuestionDecision::Accepted { answers: expected })
    );
}

#[gpui::test]
async fn provider_env_editor_uses_preset_select_and_type_dropdown_after_checkbox(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (overlays, settings_dialog) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.overlays().clone(),
            main_view.settings_dialog().clone(),
        )
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });

    let panel = settings_dialog.update(visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::Providers, cx);

        dlg.providers_panel_for_test().clone()
    });

    visual_cx.run_until_parked();

    let claude_id = ProviderId::from("claude");

    panel.update(visual_cx, |panel, cx| {
        panel.select_provider_for_test(claude_id.clone(), cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("env-preset-select-Provider")
            .is_some(),
        "quick-add preset dropdown must render"
    );
    assert!(
        visual_cx.debug_bounds("env-preset-add-Provider").is_some(),
        "quick-add plus button must render beside the preset dropdown"
    );
    assert!(
        visual_cx.debug_bounds("env-preset-Provider-0").is_none(),
        "legacy quick-add chip buttons must be removed"
    );

    // Select the second Claude preset (ANTHROPIC_AUTH_TOKEN) and add it via the quick-add action.
    panel.update(visual_cx, |panel, cx| {
        panel.select_env_preset_for_test(1, cx);
        panel.add_selected_env_preset_for_test(cx);
    });

    visual_cx.run_until_parked();

    let row_ids = panel.read_with(visual_cx, |panel, _| panel.provider_env_row_ids_for_test());

    assert_eq!(row_ids.len(), 1);

    let row_id = row_ids[0].clone();

    assert!(
        visual_cx
            .debug_bounds("env-table-header-Provider")
            .is_some(),
        "env table header must render when rows exist"
    );

    let checkbox_bounds = visual_cx
        .debug_bounds("env-checkbox-row-0")
        .expect("checkbox bounds");

    let type_bounds = visual_cx
        .debug_bounds("env-type-row-0")
        .expect("type select bounds");

    let name_bounds = visual_cx
        .debug_bounds("env-name-row-0")
        .expect("name input bounds");

    assert!(
        checkbox_bounds.right() <= type_bounds.left() && type_bounds.right() <= name_bounds.left(),
        "Type dropdown must sit between the left checkbox and name input (cb={checkbox_bounds:?}, type={type_bounds:?}, name={name_bounds:?})"
    );

    // Switch Type to Unset and verify persistence, then switch back to Set.
    panel.update(visual_cx, |panel, cx| {
        panel.set_env_row_unset_for_test(&row_id, true, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                main_view
                    .state()
                    .read(cx)
                    .provider_by_id(&claude_id)
                    .is_some_and(|p| {
                        p.env
                            .iter()
                            .any(|e| e.name == "ANTHROPIC_AUTH_TOKEN" && e.unset == Some(true))
                    })
            })
        })
        .await,
        "unset env toggle should persist to store"
    );

    let env_after_unset = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .provider_by_id(&claude_id)
            .expect("claude present")
            .env
            .clone()
    });

    assert_eq!(env_after_unset.len(), 1);
    assert_eq!(env_after_unset[0].name, "ANTHROPIC_AUTH_TOKEN");
    assert_eq!(env_after_unset[0].unset, Some(true));

    panel.update(visual_cx, |panel, cx| {
        panel.set_env_row_unset_for_test(&row_id, false, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                main_view
                    .state()
                    .read(cx)
                    .provider_by_id(&claude_id)
                    .is_some_and(|p| {
                        p.env
                            .iter()
                            .any(|e| e.name == "ANTHROPIC_AUTH_TOKEN" && e.unset.is_none())
                    })
            })
        })
        .await,
        "clearing unset env toggle should persist to store"
    );

    let env_after_set = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .provider_by_id(&claude_id)
            .expect("claude present")
            .env
            .clone()
    });

    assert_eq!(env_after_set.len(), 1);
    assert_eq!(env_after_set[0].unset, None);
}

#[gpui::test]
async fn proceed_artifact_submits_prompt_without_reentrant_panic_or_clearing_draft(
    cx: &mut TestAppContext,
) {
    struct ProceedArtifactClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        sent_prompts: Arc<Mutex<Vec<String>>>,
    }

    impl TestAgentClient for ProceedArtifactClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let events_tx = self.events_tx.clone();
            let sent_prompts = Arc::clone(&self.sent_prompts);

            Box::pin(async move {
                sent_prompts.lock().push(submission.text.clone());

                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("Proceeding: {}", submission.text),
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let ws_dir = TempDir::new().expect("ws dir");
    let sent_prompts = Arc::new(Mutex::new(Vec::new()));
    let sent_prompts_for_factory = Arc::clone(&sent_prompts);

    let factory = simple_client_factory(move |events_tx| ProceedArtifactClient {
        events_tx,
        sent_prompts: Arc::clone(&sent_prompts_for_factory),
    });

    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("in-memory bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            ws_dir.path().to_string_lossy().to_string(),
            Some("Artifact Lab".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(ws.id.clone()),
            Some(ProviderId::from("claude")),
            Some("Plan Chat".to_string()),
            cx,
        )
        .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);

        (
            ws_view.active_chat_view().expect("active chat view"),
            ws_view.composer_view().clone(),
        )
    });

    composer.update_in(visual_cx, |c, window, cx| {
        c.set_draft_text("Unsent follow-up notes", window, cx);
    });

    visual_cx.run_until_parked();

    chat_view.update(visual_cx, |_pane, cx| {
        cx.emit(ChatViewEvent::ProceedArtifact {
            chat_id: chat.chat_id.clone(),
            artifact_id: gpui::SharedString::from("plan-1"),
            title: gpui::SharedString::from("implementation_plan.md"),
            path: None,
        });
    });

    assert!(
        pump_until(visual_cx, |_vcx| !sent_prompts.lock().is_empty()).await,
        "proceeding an artifact must submit the proceed prompt without panicking"
    );

    assert_eq!(
        sent_prompts.lock().as_slice(),
        &["Proceed with implementation_plan.md".to_string()]
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Unsent follow-up notes",
        "proceeding an artifact must preserve the user's unsent composer draft"
    );
}

#[gpui::test]
async fn sidebar_pin_workspaces_and_chats_partition_reorder_close_all_and_archive(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (ws_1, ws_2, ws_3, chat_1, chat_2, chat_3) = store.update(visual_cx, |store, cx| {
        let ws_1 = store
            .add_workspace("/tmp/nmd-pin-1".to_string(), Some("Alpha".to_string()), cx)
            .expect("add ws_1");

        let ws_2 = store
            .add_workspace("/tmp/nmd-pin-2".to_string(), Some("Beta".to_string()), cx)
            .expect("add ws_2");

        let ws_3 = store
            .add_workspace("/tmp/nmd-pin-3".to_string(), Some("Gamma".to_string()), cx)
            .expect("add ws_3");

        let chat_1 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("One".to_string()), cx)
            .expect("chat_1");

        let chat_2 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("Two".to_string()), cx)
            .expect("chat_2");

        let chat_3 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("Three".to_string()), cx)
            .expect("chat_3");

        (ws_1, ws_2, ws_3, chat_1, chat_2, chat_3)
    });

    visual_cx.run_until_parked();

    // 1. Pin ws_3 via workspace context menu and confirm it moves to the top with a pin icon.
    let ws3_selector: &'static str =
        Box::leak(format!("ws-header:{}", ws_3.id.as_str()).into_boxed_str());

    let ws3_bounds = visual_cx
        .debug_bounds(ws3_selector)
        .expect("ws_3 header bounds");

    visual_cx.simulate_mouse_down(ws3_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(ws3_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    let ws_pin_btn = visual_cx
        .debug_bounds("sidebar-ws-menu-pin")
        .expect("workspace pin menu item");

    visual_cx.simulate_mouse_down(ws_pin_btn.center(), MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(ws_pin_btn.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let ws3_pin_selector: &'static str =
        Box::leak(format!("ws-pin-badge:{}", ws_3.id.as_str()).into_boxed_str());

    assert!(
        visual_cx.debug_bounds(ws3_pin_selector).is_some(),
        "pinned workspace should display a pin icon"
    );

    // Pin ws_2 as well, then verify intra-partition reorder works while cross-partition is ignored.
    store.update(visual_cx, |store, cx| {
        assert!(store.set_workspace_pinned(&ws_2.id, true, cx).unwrap());

        let ids: Vec<WorkspaceId> = store.workspaces().iter().map(|w| w.id.clone()).collect();

        assert_eq!(ids, vec![ws_3.id.clone(), ws_2.id.clone(), ws_1.id.clone()]);

        // Reordering pinned ws_2 ahead of pinned ws_3 succeeds.
        store.reorder_workspace(&ws_2.id, &ws_3.id, cx).unwrap();

        let ids: Vec<WorkspaceId> = store.workspaces().iter().map(|w| w.id.clone()).collect();

        assert_eq!(ids, vec![ws_2.id.clone(), ws_3.id.clone(), ws_1.id.clone()]);

        // Attempting to drag unpinned ws_1 into pinned ws_2 is rejected.
        store.reorder_workspace(&ws_1.id, &ws_2.id, cx).unwrap();

        let ids: Vec<WorkspaceId> = store.workspaces().iter().map(|w| w.id.clone()).collect();

        assert_eq!(ids, vec![ws_2.id.clone(), ws_3.id.clone(), ws_1.id.clone()]);
    });

    visual_cx.run_until_parked();

    // 2. Pin chat_1 via chat context menu, verify badge & ordering, and ensure new chats stay below pinned chats.
    let chat1_selector: &'static str =
        Box::leak(format!("chat-row:{}", chat_1.chat_id.as_str()).into_boxed_str());

    let chat1_bounds = visual_cx
        .debug_bounds(chat1_selector)
        .expect("chat_1 row bounds");

    visual_cx.simulate_mouse_down(chat1_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(chat1_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    let chat_pin_btn = visual_cx
        .debug_bounds("sidebar-chat-menu-pin")
        .expect("chat pin menu item");

    visual_cx.simulate_mouse_down(chat_pin_btn.center(), MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(chat_pin_btn.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let chat1_pin_selector: &'static str =
        Box::leak(format!("chat-row-pin:{}", chat_1.chat_id.as_str()).into_boxed_str());

    assert!(
        visual_cx.debug_bounds(chat1_pin_selector).is_some(),
        "pinned chat should display a pin icon"
    );

    let chat_4 = store.update(visual_cx, |store, cx| {
        assert!(store.set_chat_pinned(&chat_2.chat_id, true, cx).unwrap());

        // Reorder within pinned chats: [chat_1, chat_2] -> [chat_2, chat_1].
        store.reorder_chat_in_workspace(&ws_1.id, &chat_2.chat_id, &chat_1.chat_id, cx);

        // Cross-partition reorder (unpinned chat_3 -> pinned chat_2) is ignored.
        store.reorder_chat_in_workspace(&ws_1.id, &chat_3.chat_id, &chat_2.chat_id, cx);

        // Creating a new chat inserts it right after the pinned chats, not at index 0.
        let chat_4 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("Four".to_string()), cx)
            .expect("chat_4");

        store.ensure_chat_persisted(&chat_1.chat_id);
        store.ensure_chat_persisted(&chat_2.chat_id);
        store.ensure_chat_persisted(&chat_3.chat_id);
        store.ensure_chat_persisted(&chat_4.chat_id);

        chat_4
    });

    visual_cx.run_until_parked();

    store.read_with(visual_cx, |store, _| {
        let ws1_chat_ids: Vec<ChatId> = store
            .chats()
            .iter()
            .filter(|c| c.workspace_id == ws_1.id)
            .map(|c| c.chat_id.clone())
            .collect();

        assert_eq!(
            ws1_chat_ids,
            vec![
                chat_2.chat_id.clone(),
                chat_1.chat_id.clone(),
                chat_4.chat_id.clone(),
                chat_3.chat_id.clone(),
            ]
        );
    });

    // 3. Rehydrate from SQLite and verify pinned workspaces, pinned chats, and relative orders persist.
    let hydrated = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate state");

    let rehydrated_store = visual_cx.update(|window, cx| {
        use gpui::AppContext as _;

        let appearance = window.appearance();

        cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, appearance, cx))
    });

    rehydrated_store.read_with(visual_cx, |store, _| {
        let ws_state: Vec<(WorkspaceId, bool)> = store
            .workspaces()
            .iter()
            .map(|w| (w.id.clone(), w.pinned))
            .collect();

        assert_eq!(
            ws_state,
            vec![
                (ws_2.id.clone(), true),
                (ws_3.id.clone(), true),
                (ws_1.id.clone(), false),
            ]
        );

        let ws1_chats: Vec<(ChatId, bool)> = store
            .chats()
            .iter()
            .filter(|c| c.workspace_id == ws_1.id)
            .map(|c| (c.chat_id.clone(), c.pinned))
            .collect();

        assert_eq!(
            ws1_chats,
            vec![
                (chat_2.chat_id.clone(), true),
                (chat_1.chat_id.clone(), true),
                (chat_4.chat_id.clone(), false),
                (chat_3.chat_id.clone(), false),
            ]
        );
    });

    // 4. Close All Tabs silently skips pinned chats and only closes unpinned chats.
    let closed_count = store.update(visual_cx, |store, cx| {
        assert_eq!(store.closable_tab_count_in_workspace(&ws_1.id), 2);

        store
            .close_workspace_tabs(&ws_1.id, cx)
            .expect("close workspace tabs")
    });

    assert_eq!(closed_count, 2);

    store.read_with(visual_cx, |store, _| {
        let remaining: Vec<ChatId> = store
            .chats()
            .iter()
            .filter(|c| c.workspace_id == ws_1.id)
            .map(|c| c.chat_id.clone())
            .collect();

        assert_eq!(
            remaining,
            vec![chat_2.chat_id.clone(), chat_1.chat_id.clone()]
        );
        assert_eq!(store.closable_tab_count_in_workspace(&ws_1.id), 0);
    });

    // 5. Archiving a pinned chat clears its pinned state in SQLite.
    store.update(visual_cx, |store, cx| {
        store
            .archive_chat(&chat_2.chat_id, cx)
            .expect("archive pinned chat");
    });

    let reopen_task = store.update(visual_cx, |store, cx| {
        store.reopen_chat_from_history(&chat_2.chat_id, cx)
    });

    let reopened = reopen_task.await.expect("reopen archived chat");

    assert!(
        !reopened.pinned,
        "archived chat must be unpinned on archive"
    );
}

#[gpui::test]
async fn desktop_consensus_shortcuts_zoom_tabs_focus_model_picker_archive_and_stop(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    // 1. Default shortcuts must have zero conflicts on macOS, Windows, and Linux.
    let defaults = BTreeMap::new();

    for os in [
        OperatingSystem::Mac,
        OperatingSystem::Windows,
        OperatingSystem::Linux,
    ] {
        assert!(
            find_shortcut_conflicts(&defaults, os).is_empty(),
            "default shortcuts must have no conflicts on {os:?}"
        );
    }

    let (view, visual_cx) = mount_main_view(bridge, cx);
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (ws, chat_1, chat_2) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-shortcuts-test".to_string(),
                Some("Shortcuts".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_1 = store
            .create_chat(Some(ws.id.clone()), None, Some("First".to_string()), cx)
            .expect("chat_1");

        let chat_2 = store
            .create_chat(Some(ws.id.clone()), None, Some("Second".to_string()), cx)
            .expect("chat_2");

        (ws, chat_1, chat_2)
    });

    visual_cx.run_until_parked();

    // Focus the MainView root (outside composer input).
    let root_focus = view.read_with(visual_cx, |main_view, cx| main_view.focus_handle(cx));

    visual_cx.update(|window, cx| {
        window.focus(&root_focus, cx);
    });

    visual_cx.run_until_parked();

    let mod_prefix = if visual_cx.update(|_, cx| cx.platform_info().os == OperatingSystem::Mac) {
        "cmd"
    } else {
        "ctrl"
    };

    // 2. Font size zoom in / out / reset via shortcuts.
    let (init_chat_fs, init_tx_fs) = store.read_with(visual_cx, |s, _| {
        (
            s.preferences().font_size,
            s.preferences().transcript_font_size,
        )
    });

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-="));
    visual_cx.run_until_parked();

    let (after_in_chat, after_in_tx) = store.read_with(visual_cx, |s, _| {
        (
            s.preferences().font_size,
            s.preferences().transcript_font_size,
        )
    });

    assert_eq!(after_in_chat, init_chat_fs + 1.0);
    assert_eq!(after_in_tx, init_tx_fs + 1.0);

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}--"));
    visual_cx.simulate_keystrokes(&format!("{mod_prefix}--"));
    visual_cx.run_until_parked();

    let (after_out_chat, after_out_tx) = store.read_with(visual_cx, |s, _| {
        (
            s.preferences().font_size,
            s.preferences().transcript_font_size,
        )
    });

    assert_eq!(after_out_chat, init_chat_fs - 1.0);
    assert_eq!(after_out_tx, init_tx_fs - 1.0);

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-0"));
    visual_cx.run_until_parked();

    let (after_reset_chat, after_reset_tx) = store.read_with(visual_cx, |s, _| {
        (
            s.preferences().font_size,
            s.preferences().transcript_font_size,
        )
    });

    assert_eq!(after_reset_chat, init_chat_fs);
    assert_eq!(after_reset_tx, init_tx_fs);

    // 3. Ctrl+Tab / Ctrl+Shift+Tab cycle workspace tabs.
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_2.chat_id.clone())
    );

    visual_cx.simulate_keystrokes("ctrl-tab");
    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_1.chat_id.clone())
    );

    visual_cx.simulate_keystrokes("ctrl-shift-tab");
    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_2.chat_id.clone())
    );

    // 4. Ctrl/Cmd+L focuses the composer input when no message text is selected.
    visual_cx.update(|window, cx| {
        window.focus(&root_focus, cx);
    });

    visual_cx.run_until_parked();

    let composer_focus = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_focus_handle(cx)
    });

    assert!(!visual_cx.update(|window, _| composer_focus.is_focused(window)));

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-l"));
    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|window, _| composer_focus.is_focused(window)),
        "secondary-l must focus the composer input"
    );

    // 5. Ctrl/Cmd+Shift+M toggles the model options picker when model options exist.
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let model_slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![ChatConfigOption::select(
            "model",
            "Model",
            "sonnet",
            vec![
                ConfigSelectOption::new("sonnet", "Claude Sonnet"),
                ConfigSelectOption::new("opus", "Claude Opus"),
            ],
        )],
        ..ViewSlots::default()
    };

    composer.update(visual_cx, |c, cx| {
        c.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                chat_2.provider_id.clone(),
                chat_2.provider_type,
                true,
                &model_slots,
                false,
            ),
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(!composer.read_with(visual_cx, |c, cx| c.is_model_dropdown_open_for_test(cx)));

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-shift-m"));
    visual_cx.run_until_parked();

    assert!(
        composer.read_with(visual_cx, |c, cx| c.is_model_dropdown_open_for_test(cx)),
        "secondary-shift-m must open the model picker"
    );

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-shift-m"));
    visual_cx.run_until_parked();

    assert!(
        !composer.read_with(visual_cx, |c, cx| c.is_model_dropdown_open_for_test(cx)),
        "pressing secondary-shift-m again must close the model picker"
    );

    // 6. Global Escape when focused outside composer closes FindBar first before stopping.
    visual_cx.update(|window, cx| {
        window.focus(&root_focus, cx);
    });

    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    visual_cx.run_until_parked();

    let chat_pane = view
        .read_with(visual_cx, |v, cx| {
            v.workspace_view().read(cx).active_chat_view_for_test()
        })
        .expect("active chat pane");

    assert!(chat_pane.read_with(visual_cx, |p, _| p.is_find_open()));

    visual_cx.update(|window, cx| {
        window.focus(&root_focus, cx);
    });

    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(
        !chat_pane.read_with(visual_cx, |p, _| p.is_find_open()),
        "global Escape should close an open FindBar first"
    );

    // 7. Ctrl/Cmd+Shift+A ignores an empty chat and archives once it has content.
    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-shift-a"));
    visual_cx.run_until_parked();

    store.read_with(visual_cx, |s, _| {
        let remaining: Vec<ChatId> = s
            .chats()
            .iter()
            .filter(|c| c.workspace_id == ws.id)
            .map(|c| c.chat_id.clone())
            .collect();

        assert_eq!(
            remaining,
            vec![chat_2.chat_id.clone(), chat_1.chat_id.clone()],
            "archive shortcut must not archive an empty chat tab"
        );
    });

    store.update(visual_cx, |store, cx| {
        store.sync_chat_updated_at(&chat_2.chat_id, now_ms(), cx);
    });

    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-shift-a"));
    visual_cx.run_until_parked();

    store.read_with(visual_cx, |s, _| {
        let remaining: Vec<ChatId> = s
            .chats()
            .iter()
            .filter(|c| c.workspace_id == ws.id)
            .map(|c| c.chat_id.clone())
            .collect();

        assert_eq!(remaining, vec![chat_1.chat_id.clone()]);
    });
}

#[gpui::test]
async fn right_sidebar_toggle_btw_side_tabs_hide_reopen_delete_and_zero_sidebar_redraw(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (ws, main_chat) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-right-sidebar-test".to_string(),
                Some("SidePanel".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat = store
            .create_chat(Some(ws.id.clone()), None, Some("Main Chat".to_string()), cx)
            .expect("main_chat");

        // Disable spring animations so redraw-count assertions measure store/layout isolation
        // instead of real-time wall-clock spring frames from Step 1's panel opening.
        store.set_reduce_motion(true, cx);

        (ws, chat)
    });

    visual_cx.run_until_parked();

    let sidebar = view.read_with(visual_cx, |v, _| v.sidebar().clone());
    let topbar = view.read_with(visual_cx, |v, _| v.topbar().clone());

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    // 1. Topbar toggle button opens the right sidebar without redrawing SidebarView.
    let data_rev_before = store.read_with(visual_cx, |s, _| s.data_revision());
    let sidebar_renders_before = sidebar.read_with(visual_cx, |s, _| s.render_count());

    assert!(
        visual_cx.debug_bounds("right-sidebar-pane").is_none(),
        "right sidebar should start closed"
    );

    let toggle_bounds = visual_cx
        .debug_bounds("topbar-toggle-right-sidebar")
        .expect("topbar right-sidebar toggle button must be visible");

    visual_cx.simulate_click(toggle_bounds.center(), Modifiers::default());
    visual_cx.run_until_parked();

    assert!(
        store.read_with(visual_cx, |s, _| s.is_right_panel_open(&main_chat.chat_id)),
        "clicking topbar toggle must open the right panel"
    );
    assert!(
        visual_cx.debug_bounds("right-sidebar-pane").is_some(),
        "right-sidebar-pane must be rendered when open"
    );
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        sidebar_renders_before,
        "opening right sidebar must not redraw SidebarView"
    );

    // 2. Pure right-panel store mutations (create side chat, switch tabs, hide, reopen,
    //    width live drag) must cause zero SidebarView and zero TopbarView redraws while open.
    let topbar_renders_while_open = topbar.read_with(visual_cx, |t, _| t.render_count());

    let s_direct = store
        .update(visual_cx, |s, cx| {
            s.create_side_chat(&main_chat.chat_id, Some("Direct".to_string()), cx)
        })
        .await
        .expect("create direct side chat");

    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.data_revision()),
        data_rev_before,
        "creating a side chat must not bump data_revision"
    );
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        sidebar_renders_before,
        "creating a side chat must not redraw SidebarView"
    );
    assert_eq!(
        topbar.read_with(visual_cx, |t, _| t.render_count()),
        topbar_renders_while_open,
        "creating a side chat while right panel is already open must not redraw TopbarView"
    );

    // Live ratio drag must not redraw SidebarView (TopbarView is the main-column header so its
    // PaneSlot legitimately re-layouts as the main column narrows).
    store.update(visual_cx, |s, cx| {
        s.set_right_panel_ratio_live(0.55, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        sidebar_renders_before,
        "dragging right sidebar width must not redraw SidebarView"
    );

    // Delete the temporary direct side chat cleanly before testing /btw slash command flow.
    store.update(visual_cx, |s, cx| {
        s.delete_side_chat(&main_chat.chat_id, &s_direct.chat_id, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        sidebar_renders_before,
        "deleting a side chat must not redraw SidebarView"
    );

    // 3. Submitting /btw from main composer opens a new side-chat tab without entering left sidebar.
    composer.update_in(visual_cx, |c, window, cx| {
        c.set_draft_text("/btw", window, cx);
        c.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.right_panel_state(&main_chat.chat_id).open_tabs.len() == 1
            })
        })
        .await,
        "/btw must asynchronously open a new side-chat tab"
    );

    let side_chat_1 = store.read_with(visual_cx, |s, _| {
        let panel = s.right_panel_state(&main_chat.chat_id);

        assert_eq!(panel.open_tabs.len(), 1);
        assert_eq!(panel.side_chats.len(), 1);
        assert_eq!(s.chats().len(), 1, "side chat must not enter left sidebar");

        panel.side_chats[0].chat_id.clone()
    });

    // 4. Clicking '+' in the right sidebar tab strip creates a second tab (multi-tab).
    let plus_bounds = visual_cx
        .debug_bounds("right-sidebar-new-tab-btn")
        .expect("right-sidebar-new-tab-btn must be visible");

    visual_cx.simulate_click(plus_bounds.center(), Modifiers::default());

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.right_panel_state(&main_chat.chat_id).open_tabs.len() == 2
            })
        })
        .await,
        "clicking '+' must open a second side-chat tab"
    );

    let side_chat_2 = store.read_with(visual_cx, |s, _| {
        let panel = s.right_panel_state(&main_chat.chat_id);

        assert_eq!(panel.open_tabs.len(), 2);
        assert_eq!(panel.side_chats.len(), 2);

        panel
            .active_side_chat_id()
            .cloned()
            .expect("second tab active")
    });

    assert_ne!(side_chat_1, side_chat_2);

    // 5. Closing tab 1 via its 'x' button only hides it (not deleted) and reveals hidden history.
    let sidebar_before_hide = sidebar.read_with(visual_cx, |s, _| s.render_count());

    let close_selector: &'static str =
        Box::leak(format!("right-sidebar-tab-close-{}", side_chat_1.as_str()).into_boxed_str());

    let close_bounds = visual_cx
        .debug_bounds(close_selector)
        .expect("close button for tab 1 must be visible");

    visual_cx.simulate_click(close_bounds.center(), Modifiers::default());
    visual_cx.run_until_parked();

    store.read_with(visual_cx, |s, _| {
        let panel = s.right_panel_state(&main_chat.chat_id);

        assert_eq!(panel.open_tabs.len(), 1);
        assert_eq!(panel.side_chats.len(), 2);
        assert_eq!(panel.hidden_side_chats().len(), 1);
        assert_eq!(panel.hidden_side_chats()[0].chat_id, side_chat_1);
    });

    assert!(
        visual_cx
            .debug_bounds("right-sidebar-hidden-history-trigger")
            .is_some(),
        "hidden history button must appear when side chats are hidden"
    );
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        sidebar_before_hide,
        "hiding a side-chat tab must not redraw SidebarView"
    );

    // 6. Explicit delete via header Trash + inline Confirm deletes side_chat_2 from storage and state.
    let del_bounds = visual_cx
        .debug_bounds("side-chat-delete-btn")
        .expect("side-chat-delete-btn must be visible");

    visual_cx.simulate_click(del_bounds.center(), Modifiers::default());
    visual_cx.run_until_parked();

    let confirm_bounds = visual_cx
        .debug_bounds("side-chat-delete-confirm")
        .expect("inline delete confirmation button must appear");

    visual_cx.simulate_click(confirm_bounds.center(), Modifiers::default());
    visual_cx.run_until_parked();

    store.read_with(visual_cx, |s, _| {
        let panel = s.right_panel_state(&main_chat.chat_id);

        assert_eq!(panel.open_tabs.len(), 0);
        assert_eq!(panel.side_chats.len(), 1);
        assert_eq!(panel.hidden_side_chats()[0].chat_id, side_chat_1);
        assert_eq!(
            s.chats().iter().filter(|c| c.workspace_id == ws.id).count(),
            1
        );
    });

    // 7. Clicking the hidden row in empty state reopens side_chat_1 without redrawing SidebarView.
    let sidebar_before_reopen = sidebar.read_with(visual_cx, |s, _| s.render_count());

    let hidden_row_selector: &'static str =
        Box::leak(format!("right-sidebar-hidden-row-{}", side_chat_1.as_str()).into_boxed_str());

    let hidden_row_bounds = visual_cx
        .debug_bounds(hidden_row_selector)
        .expect("hidden side chat row must appear in empty state");

    visual_cx.simulate_click(hidden_row_bounds.center(), Modifiers::default());
    visual_cx.run_until_parked();

    store.read_with(visual_cx, |s, _| {
        let panel = s.right_panel_state(&main_chat.chat_id);

        assert_eq!(panel.open_tabs.len(), 1);
        assert_eq!(panel.active_side_chat_id(), Some(&side_chat_1));
    });

    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        sidebar_before_reopen,
        "reopening a hidden side-chat tab must keep SidebarView render count flat"
    );
}

#[gpui::test]
async fn right_sidebar_toggle_animates_with_spring_snaps_on_chat_switch_and_respects_reduce_motion(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (chat_a, chat_b) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-right-sidebar-anim-test".to_string(),
                Some("RightAnim".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_a = store
            .create_chat(Some(ws.id.clone()), None, Some("Chat A".to_string()), cx)
            .expect("chat_a");

        let chat_b = store
            .create_chat(Some(ws.id.clone()), None, Some("Chat B".to_string()), cx)
            .expect("chat_b");

        store.select_chat(&chat_a.chat_id, cx);

        (chat_a, chat_b)
    });

    visual_cx.run_until_parked();

    let sidebar = view.read_with(visual_cx, |v, _| v.sidebar().clone());
    let sidebar_renders_before = sidebar.read_with(visual_cx, |s, _| s.render_count());

    // Initially closed at 0px with right-sidebar-pane unmounted.
    let closed_initial = f32::from(
        visual_cx
            .debug_bounds("right-sidebar-animated-wrapper")
            .expect("initial right sidebar wrapper")
            .size
            .width,
    );

    assert!(closed_initial <= 0.5);
    assert!(visual_cx.debug_bounds("right-sidebar-pane").is_none());

    // 1. Toggling right sidebar on current chat animates smoothly open.
    store.update(visual_cx, |store, cx| {
        store.toggle_right_panel(&chat_a.chat_id, cx);
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(50));

    let open_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        open_callbacks > 0,
        "opening right sidebar should schedule spring frames"
    );

    let mid_open_width = f32::from(
        visual_cx
            .debug_bounds("right-sidebar-animated-wrapper")
            .expect("mid-open right sidebar wrapper")
            .size
            .width,
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(600));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let settled_open_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        settled_open_callbacks, 0,
        "settled right sidebar open spring must not schedule idle frames"
    );

    let full_open_width = f32::from(
        visual_cx
            .debug_bounds("right-sidebar-animated-wrapper")
            .expect("settled open right sidebar wrapper")
            .size
            .width,
    );

    assert!(
        mid_open_width > 5.0 && mid_open_width < full_open_width - 5.0,
        "right sidebar should animate smoothly mid-open, got {mid_open_width} (target {full_open_width})"
    );
    assert!(visual_cx.debug_bounds("right-sidebar-pane").is_some());
    assert!(
        visual_cx
            .debug_bounds("right-sidebar-close-panel-btn")
            .is_none(),
        "redundant right-sidebar close button should be removed in favor of topbar toggle"
    );

    // Titlebar-row alignment: left cluster, main header, right sidebar tab strip, and right
    // cluster all sit flush at y = 0 with height = TITLEBAR_HEIGHT and zero overlap.
    let main_header = visual_cx
        .debug_bounds("topbar-main-header")
        .expect("topbar-main-header bounds");

    let tab_strip = visual_cx
        .debug_bounds("right-sidebar-tab-strip")
        .expect("right-sidebar-tab-strip bounds");

    let left_cluster = visual_cx
        .debug_bounds("topbar-left-cluster")
        .expect("topbar-left-cluster bounds");

    let right_cluster = visual_cx
        .debug_bounds("topbar-right-cluster")
        .expect("topbar-right-cluster bounds");

    let new_tab_btn = visual_cx
        .debug_bounds("right-sidebar-new-tab-btn")
        .expect("right-sidebar-new-tab-btn bounds");

    let drawer_btn = visual_cx
        .debug_bounds("topbar-toggle-terminal-drawer")
        .expect("topbar-toggle-terminal-drawer bounds");

    assert!(
        visual_cx.debug_bounds("topbar-find-in-chat").is_none(),
        "topbar-find-in-chat button should be removed from main header"
    );
    assert_eq!(main_header.origin.y, px(0.0));
    assert_eq!(tab_strip.origin.y, px(0.0));
    assert_eq!(left_cluster.origin.y, px(0.0));
    assert_eq!(right_cluster.origin.y, px(0.0));
    assert_eq!(main_header.size.height, px(TITLEBAR_HEIGHT));
    assert_eq!(tab_strip.size.height, px(TITLEBAR_HEIGHT));
    assert!(
        drawer_btn.right() <= main_header.right(),
        "main-chat actions must stay inside main header"
    );
    assert!(
        drawer_btn.right() < tab_strip.origin.x,
        "main-chat actions must sit to the left of right sidebar tab strip"
    );
    assert!(
        new_tab_btn.right() <= right_cluster.origin.x + px(1.0),
        "right sidebar tab strip actions must not overlap floating top-right cluster: btn_right={:?}, cluster_x={:?}",
        new_tab_btn.right(),
        right_cluster.origin.x
    );
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        sidebar_renders_before,
        "animating right sidebar must not redraw SidebarView"
    );

    // 2. Switching to Chat B (where right panel is closed) snaps immediately without animating.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });

    visual_cx.run_until_parked();

    let switch_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        switch_callbacks, 0,
        "switching chats must snap right sidebar without scheduling spring frames"
    );

    let snapped_closed = f32::from(
        visual_cx
            .debug_bounds("right-sidebar-animated-wrapper")
            .expect("snapped closed wrapper on chat switch")
            .size
            .width,
    );

    assert!(snapped_closed <= 0.5);
    assert!(visual_cx.debug_bounds("right-sidebar-pane").is_none());

    // Switching back to Chat A snaps open immediately.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_a.chat_id, cx);
    });

    visual_cx.run_until_parked();

    let switch_back_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(switch_back_callbacks, 0);

    let snapped_open = f32::from(
        visual_cx
            .debug_bounds("right-sidebar-animated-wrapper")
            .expect("snapped open wrapper on chat switch back")
            .size
            .width,
    );

    assert!((snapped_open - full_open_width).abs() < 1.0);

    // 3. Toggling right sidebar closed animates back to 0px and unmounts right-sidebar-pane.
    store.update(visual_cx, |store, cx| {
        store.toggle_right_panel(&chat_a.chat_id, cx);
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(50));

    let close_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(close_callbacks > 0);

    let mid_close_width = f32::from(
        visual_cx
            .debug_bounds("right-sidebar-animated-wrapper")
            .expect("mid-close right sidebar wrapper")
            .size
            .width,
    );

    assert!(
        mid_close_width > 5.0 && mid_close_width < full_open_width - 5.0,
        "right sidebar should animate smoothly mid-close, got {mid_close_width} (from {full_open_width})"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(600));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );
    assert!(visual_cx.debug_bounds("right-sidebar-pane").is_none());

    // 4. Under reduce_motion, reopening snaps immediately with zero scheduled frames.
    store.update(visual_cx, |store, cx| {
        store.set_reduce_motion(true, cx);
        store.toggle_right_panel(&chat_a.chat_id, cx);
    });

    visual_cx.run_until_parked();

    let reduced_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        reduced_callbacks, 0,
        "reduce_motion must skip right sidebar animation frames"
    );

    let reduced_width = f32::from(
        visual_cx
            .debug_bounds("right-sidebar-animated-wrapper")
            .expect("reduced motion reopened wrapper")
            .size
            .width,
    );

    assert!((reduced_width - full_open_width).abs() < 1.0);
}

#[gpui::test]
async fn composer_context_usage_popover_isolates_redraws_and_renders_details(
    cx: &mut TestAppContext,
) {
    use nmd_protocol::chat::{
        ChatSessionStats, ContextComposition, ContextSegment, ContextUsageScope, ScopedTokenUsage,
        TokenUsageBreakdown,
    };

    init_test_app(cx);

    let dir = TempDir::new().expect("temp dir");
    let bridge = AppRuntime::open_in_memory(dir.path()).expect("open bridge");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("ContextUsageTest".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let chat_a = store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, Some("Chat A".to_string()), cx)
            .expect("create chat A")
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let popover = composer.read_with(visual_cx, |c, _| c.context_usage_popover_for_test());
    let provider_id = ProviderId::from("claude");

    let initial_slots = ViewSlots {
        phase: ChatPhase::Ready,
        usage: Some(ContextUsage {
            used_tokens: 150_000,
            window_tokens: 200_000,
            current: Some(TokenUsageBreakdown {
                total_tokens: 150_000,
                input_tokens: Some(140_000),
                cache_read_input_tokens: Some(110_000),
                cache_write_input_tokens: Some(10_000),
                output_tokens: Some(10_000),
                reasoning_output_tokens: None,
            }),
            cumulative: Some(ScopedTokenUsage {
                scope: ContextUsageScope::LastTurn,
                breakdown: TokenUsageBreakdown {
                    total_tokens: 310_000,
                    input_tokens: Some(295_000),
                    cache_read_input_tokens: Some(250_000),
                    cache_write_input_tokens: Some(20_000),
                    output_tokens: Some(15_000),
                    reasoning_output_tokens: None,
                },
            }),
        }),
        ..ViewSlots::default()
    };

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &initial_slots,
                false,
            )
            .with_chat_id(chat_a.chat_id.clone()),
            cx,
        );
    });

    visual_cx.run_until_parked();

    let trigger_bounds = visual_cx
        .debug_bounds("composer-context-usage")
        .expect("18px ring trigger must render when usage is present");

    // Updating only composition & session stats while the popover is closed and ring ratio
    // is unchanged must NOT redraw ComposerView or ContextUsagePopover.
    let composer_renders_before = composer.read_with(visual_cx, |c, _| c.render_count());
    let popover_renders_before = popover.read_with(visual_cx, |p, _| p.render_count());

    let enriched_slots = ViewSlots {
        context_composition: Some(ContextComposition {
            segments: vec![
                ContextSegment {
                    label: "System prompt".to_string(),
                    tokens: 25_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "Messages".to_string(),
                    tokens: 125_000,
                    color: None,
                    deferred: false,
                },
            ],
            used_tokens: 150_000,
            max_tokens: Some(200_000),
            raw_max_tokens: None,
            auto_compact_threshold: None,
        }),
        session_stats: Some(ChatSessionStats {
            turns: 3,
            steps: 9,
            model_ms: 42_000,
            tool_ms: 8_000,
            decode_tokens: 3_000,
            decode_ms: 30_000,
        }),
        ..initial_slots.clone()
    };

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &enriched_slots,
                false,
            )
            .with_chat_id(chat_a.chat_id.clone()),
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.render_count()),
        composer_renders_before,
        "detail-only context updates must not redraw ComposerView"
    );
    assert_eq!(
        popover.read_with(visual_cx, |p, _| p.render_count()),
        popover_renders_before,
        "closed popover with unchanged ring ratio must skip redraw"
    );

    // Updating usage ratio while visible must redraw only the leaf popover, never ComposerView.
    let higher_usage_slots = ViewSlots {
        usage: Some(ContextUsage {
            used_tokens: 170_000,
            ..enriched_slots.usage.unwrap()
        }),
        ..enriched_slots.clone()
    };

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &higher_usage_slots,
                false,
            )
            .with_chat_id(chat_a.chat_id.clone()),
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        popover.read_with(visual_cx, |p, _| p.render_count()) > popover_renders_before,
        "leaf ring entity must redraw when ratio changes"
    );

    // Opening the popover mounts the detail card with adaptive height showing every section.
    popover.update(visual_cx, |p, cx| {
        p.open_popover_for_test(trigger_bounds, cx);
    });

    visual_cx.run_until_parked();

    let popover_bounds = visual_cx
        .debug_bounds("composer-context-usage-popover")
        .expect("context usage detail popover card must mount when opened");

    let cumulative_bounds = visual_cx
        .debug_bounds("composer-context-usage-section-cumulative")
        .expect("cumulative usage section must render inside the popover");

    assert!(
        f32::from(popover_bounds.size.height) > 480.0,
        "full 4-section popover must grow past the old 384px body cap, got {}",
        f32::from(popover_bounds.size.height)
    );
    assert!(
        f32::from(cumulative_bounds.bottom()) <= f32::from(popover_bounds.bottom()) + 0.5,
        "last section must fit completely inside popover bounds without clipping: section bottom {} > card bottom {}",
        f32::from(cumulative_bounds.bottom()),
        f32::from(popover_bounds.bottom())
    );

    // Adding more composition segments must further expand the popover height automatically.
    let expanded_composition_slots = ViewSlots {
        context_composition: Some(ContextComposition {
            segments: vec![
                ContextSegment {
                    label: "System prompt".to_string(),
                    tokens: 25_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "System tools".to_string(),
                    tokens: 18_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "MCP tools".to_string(),
                    tokens: 12_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "Memory files".to_string(),
                    tokens: 8_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "Custom agents".to_string(),
                    tokens: 6_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "Messages".to_string(),
                    tokens: 101_000,
                    color: None,
                    deferred: false,
                },
            ],
            used_tokens: 170_000,
            max_tokens: Some(200_000),
            raw_max_tokens: None,
            auto_compact_threshold: None,
        }),
        ..higher_usage_slots.clone()
    };

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &expanded_composition_slots,
                false,
            )
            .with_chat_id(chat_a.chat_id.clone()),
            cx,
        );
    });

    visual_cx.run_until_parked();

    let expanded_popover_bounds = visual_cx
        .debug_bounds("composer-context-usage-popover")
        .expect("expanded popover bounds");

    let expanded_cumulative_bounds = visual_cx
        .debug_bounds("composer-context-usage-section-cumulative")
        .expect("expanded cumulative section bounds");

    assert!(
        f32::from(expanded_popover_bounds.size.height)
            > f32::from(popover_bounds.size.height) + 40.0,
        "adding 4 composition rows must increase popover height: before={}, after={}",
        f32::from(popover_bounds.size.height),
        f32::from(expanded_popover_bounds.size.height)
    );
    assert!(
        f32::from(expanded_cumulative_bounds.bottom())
            <= f32::from(expanded_popover_bounds.bottom()) + 0.5,
        "expanded popover must still show the last section completely without clipping: section bottom {} > card bottom {}",
        f32::from(expanded_cumulative_bounds.bottom()),
        f32::from(expanded_popover_bounds.bottom())
    );

    // Settled open popover must not keep redrawing while idle.
    let settled_renders = popover.read_with(visual_cx, |p, _| p.render_count());

    visual_cx.run_until_parked();

    assert_eq!(
        popover.read_with(visual_cx, |p, _| p.render_count()),
        settled_renders,
        "settled open popover must incur zero idle redraws"
    );

    // Shrinking back to header-only usage must collapse popover height tightly around the header.
    let minimal_usage_slots = ViewSlots {
        phase: ChatPhase::Ready,
        usage: Some(ContextUsage::new(40_000, 200_000)),
        ..ViewSlots::default()
    };

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &minimal_usage_slots,
                false,
            )
            .with_chat_id(chat_a.chat_id.clone()),
            cx,
        );
    });

    visual_cx.run_until_parked();

    let minimal_popover_bounds = visual_cx
        .debug_bounds("composer-context-usage-popover")
        .expect("minimal popover bounds");

    assert!(
        f32::from(minimal_popover_bounds.size.height) < 120.0,
        "header-only popover must shrink tightly to its content height, got {}",
        f32::from(minimal_popover_bounds.size.height)
    );

    // Switching chats immediately closes the popover.
    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &ViewSlots::default(),
                false,
            )
            .with_chat_id(ChatId::from("chat-b")),
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        !popover.read_with(visual_cx, |p, _| p.is_popover_open()),
        "switching chats must close the context usage popover"
    );
}

#[gpui::test]
async fn find_in_chat_topbar_button_and_side_chat_routing(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let main_chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-find-routing-test".to_string(),
                Some("FindRouting".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Main Chat".to_string()), cx)
            .expect("main_chat")
    });

    visual_cx.run_until_parked();

    let sidebar = view.read_with(visual_cx, |v, _| v.sidebar().clone());
    let topbar = view.read_with(visual_cx, |v, _| v.topbar().clone());

    let main_chat_view = view
        .read_with(visual_cx, |v, cx| {
            v.workspace_view().read(cx).active_chat_view_for_test()
        })
        .expect("active main chat view");

    // 1. Topbar omits the redundant Find-in-Chat button; triggering FindInChat via shortcut
    //    opens main ChatView FindBar without bumping AppState revisions, and typing queries
    //    into FindBar must not redraw TopbarView or SidebarView.
    let data_rev_before = store.read_with(visual_cx, |s, _| s.data_revision());
    let settings_rev_before = store.read_with(visual_cx, |s, _| s.settings_revision());

    assert!(
        visual_cx.debug_bounds("topbar-find-in-chat").is_none(),
        "topbar must not render the find-in-chat button"
    );

    let mod_prefix = visual_cx.update(|_w, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd"
        } else {
            "ctrl"
        }
    });

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    visual_cx.run_until_parked();

    assert!(
        main_chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "FindInChat shortcut must open the main chat FindBar"
    );

    let main_viewport_sel: &'static str =
        Box::leak(format!("chat-view:{}", main_chat.chat_id.as_str()).into_boxed_str());

    let main_find_sel: &'static str =
        Box::leak(format!("chat-find-bar:{}", main_chat.chat_id.as_str()).into_boxed_str());

    let main_viewport = visual_cx
        .debug_bounds(main_viewport_sel)
        .expect("main empty chat viewport bounds");

    let main_find_bounds = visual_cx
        .debug_bounds(main_find_sel)
        .expect("main empty chat FindBar bounds");

    assert!(
        main_find_bounds.top() >= main_viewport.top()
            && main_find_bounds.bottom() <= main_viewport.bottom()
            && main_find_bounds.left() >= main_viewport.left()
            && main_find_bounds.right() <= main_viewport.right(),
        "empty main chat FindBar ({main_find_bounds:?}) must be visible inside viewport ({main_viewport:?})"
    );
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.data_revision()),
        data_rev_before,
        "opening FindBar must not bump AppState data_revision"
    );
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.settings_revision()),
        settings_rev_before,
        "opening FindBar must not bump AppState settings_revision"
    );

    let topbar_renders_after_open = topbar.read_with(visual_cx, |t, _| t.render_count());
    let sidebar_renders_after_open = sidebar.read_with(visual_cx, |s, _| s.render_count());

    main_chat_view.update(visual_cx, |pane, cx| {
        pane.set_find_query("needle", cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        topbar.read_with(visual_cx, |t, _| t.render_count()),
        topbar_renders_after_open,
        "updating FindBar query must not redraw TopbarView"
    );
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        sidebar_renders_after_open,
        "updating FindBar query must not redraw SidebarView"
    );

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(
        !main_chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "Escape should close main chat FindBar"
    );

    // 2. Opening a side chat and pressing secondary-f while focused inside SideChatPane
    //    opens the side chat FindBar instead of the main chat FindBar.
    store.update(visual_cx, |store, cx| {
        store.toggle_right_panel(&main_chat.chat_id, cx);
    });

    let side = store
        .update(visual_cx, |store, cx| {
            store.create_side_chat(&main_chat.chat_id, Some("Side".to_string()), cx)
        })
        .await
        .expect("create side chat");

    visual_cx.run_until_parked();

    // Let the right sidebar open spring settle so buttons inside it are unclipped for hit testing.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(600));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let right_sidebar = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).right_sidebar().clone()
    });

    let (side_chat_view, side_input_focus) = right_sidebar.read_with(visual_cx, |panel, cx| {
        (
            panel
                .active_side_chat_view_for_test(cx)
                .expect("active side chat view"),
            panel
                .active_side_chat_focus_handle_for_test(cx)
                .expect("active side chat focus handle"),
        )
    });

    visual_cx.update(|window, cx| {
        window.focus(&side_input_focus, cx);
    });

    visual_cx.run_until_parked();

    let mod_prefix = visual_cx.update(|_w, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd"
        } else {
            "ctrl"
        }
    });

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    visual_cx.run_until_parked();

    assert!(
        side_chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "FindInChat while focused in SideChatPane must open the side chat FindBar"
    );

    let side_viewport_sel: &'static str =
        Box::leak(format!("chat-view:{}", side.chat_id.as_str()).into_boxed_str());

    let side_find_sel: &'static str =
        Box::leak(format!("chat-find-bar:{}", side.chat_id.as_str()).into_boxed_str());

    let side_viewport = visual_cx
        .debug_bounds(side_viewport_sel)
        .expect("side chat viewport bounds");

    let side_find_bounds = visual_cx
        .debug_bounds(side_find_sel)
        .expect("side chat FindBar bounds");

    assert!(
        side_find_bounds.top() >= side_viewport.top()
            && side_find_bounds.bottom() <= side_viewport.bottom()
            && side_find_bounds.left() >= side_viewport.left()
            && side_find_bounds.right() <= side_viewport.right(),
        "side chat FindBar ({side_find_bounds:?}) must be visible inside viewport ({side_viewport:?})"
    );
    assert!(
        !main_chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "FindInChat routed to SideChatPane must not open the main chat FindBar"
    );

    // Pressing Escape closes the side chat FindBar and returns focus to the side chat input.
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(
        !side_chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "Escape must close the side chat FindBar"
    );
    assert!(
        visual_cx.update(|window, _cx| side_input_focus.is_focused(window)),
        "closing side chat FindBar must return focus to the side chat input, not the main composer"
    );

    // Clicking the side-chat header find button also opens the side chat FindBar.
    let side_find_btn = visual_cx
        .debug_bounds("side-chat-find-btn")
        .expect("side-chat-find-btn must be visible in side chat header");

    visual_cx.simulate_click(side_find_btn.center(), Modifiers::default());
    visual_cx.run_until_parked();

    assert!(
        side_chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "clicking side-chat-find-btn must open the side chat FindBar"
    );
}

#[gpui::test]
async fn find_in_chat_routes_to_subagent_sheet_and_escape_closes_find_first(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");

    let state = Arc::new(ScriptedSubagentState {
        events_tx: Mutex::new(None),
        turn_release: Mutex::new(None),
        stopped_subagents: Mutex::new(Vec::new()),
    });

    let state_for_factory = Arc::clone(&state);

    let bridge = AppRuntime::open_in_memory_with_factory(
        data_dir.path(),
        Some(simple_client_factory(move |tx| {
            *state_for_factory.events_tx.lock() = Some(tx);

            ScriptedSubagentClient {
                state: Arc::clone(&state_for_factory),
            }
        })),
    )
    .expect("open runtime bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| v.state().read(cx).runtime_ready())
        })
        .await,
        "runtime must boot"
    );

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("SubagentFindRepo".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(
                Some(ws.id),
                None,
                Some("Subagent Find Test".to_string()),
                cx,
            )
            .expect("create chat");
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Inspect subagent transcript", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |_| state.events_tx.lock().is_some()).await,
        "mock client must start and expose events channel"
    );

    let tx = state.events_tx.lock().as_ref().expect("events tx").clone();

    let mut delta = SubagentDelta::new(SubagentId::from("provisional:find-1"));

    delta.label = Some("Searchable Worker".to_string());
    delta.status = Some(SubagentStatus::Running);
    delta.started_at_ms = Some(now_ms());
    delta.has_transcript = Some(true);

    tx.send(ClientEvent::SubagentUpserted(delta))
        .expect("send subagent");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-card:provisional:find-1")
                .is_some()
        })
        .await,
        "subagent card must render"
    );

    click_debug_no_park(visual_cx, "subagent-card-open:provisional:find-1");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-sheet-drawer").is_some()
        })
        .await,
        "SubagentSheet must open"
    );

    tx.send(ClientEvent::SubagentTranscript {
        subagent_id: SubagentId::from("provisional:find-1"),
        parent_subagent_id: None,
        event: TranscriptEvent::AssistantTextDelta(
            "Subagent searchable token alpha-99".to_string(),
        ),
    })
    .expect("send subagent transcript delta");

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| {
                v.workspace_view()
                    .read(cx)
                    .subagent_sheet()
                    .is_some_and(|sheet| sheet.read(cx).chat_view().read(cx).row_count() > 0)
            })
        })
        .await,
        "SubagentSheet must render transcript rows before find"
    );

    let main_chat_view = view
        .read_with(visual_cx, |v, cx| {
            v.workspace_view().read(cx).active_chat_view_for_test()
        })
        .expect("main chat view");

    let subagent_chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .subagent_sheet()
            .expect("open subagent sheet")
            .read(cx)
            .chat_view()
            .clone()
    });

    let mod_prefix = visual_cx.update(|_w, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd"
        } else {
            "ctrl"
        }
    });

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    visual_cx.run_until_parked();

    assert!(
        subagent_chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "FindInChat while SubagentSheet is open must open the SubagentSheet FindBar"
    );
    assert!(
        !main_chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "FindInChat while SubagentSheet is open must not open the main chat FindBar"
    );

    // First Escape closes only the SubagentSheet FindBar while keeping the sheet open.
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(
        !subagent_chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "first Escape must close the SubagentSheet FindBar"
    );
    assert!(
        view.read_with(visual_cx, |v, cx| v
            .workspace_view()
            .read(cx)
            .subagent_sheet()
            .is_some()),
        "first Escape must keep SubagentSheet open after closing its FindBar"
    );

    // Second Escape closes the SubagentSheet itself.
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(
        view.read_with(visual_cx, |v, cx| v
            .workspace_view()
            .read(cx)
            .subagent_sheet()
            .is_none()),
        "second Escape must close SubagentSheet once FindBar is closed"
    );
}

#[gpui::test]
async fn chat_single_click_restores_composer_focus_across_states(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-click-focus-matrix".to_string(),
                Some("ClickMatrix".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Click Matrix".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let composer_handle = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_focus_handle(cx)
    });

    let root_handle = view.read_with(visual_cx, |v, cx| v.focus_handle(cx));

    let chat_view = view
        .read_with(visual_cx, |v, cx| {
            v.workspace_view().read(cx).active_chat_view_for_test()
        })
        .expect("active chat view");

    // Empty chat: MouseDown must not steal focus to MainView, and clicking while FindBar is open
    // must still return focus to composer.
    let viewport = visual_cx.update(|w, _| w.viewport_size());
    let empty_chat_pos = point(viewport.width * 0.65, viewport.height * 0.35);

    assert!(visual_cx.update(|w, _| composer_handle.is_focused(w)));

    visual_cx.simulate_mouse_down(empty_chat_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "MouseDown on empty chat must not steal focus from composer"
    );

    visual_cx.simulate_mouse_up(empty_chat_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.update(|w, _| composer_handle.is_focused(w)));

    // Populate with a user message and assistant message containing a fenced code block.
    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat.chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("cm-u1"),
                        turn: 1,
                        text: "Hello world".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1_750_000_000_000,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("cm-a1"),
                        turn: 1,
                        text: "Plain reply paragraph.\n\n```rust\nfn main() {}\n```".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: false,
                        created_at_ms: 1_750_000_001_000,
                    })),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Click Matrix".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let reply_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 0))
        .expect("reply bounds");

    // Case 1: Focus on root, plain single click on text WITH frame render between mouse down & up.
    visual_cx.update(|window, cx| window.focus(&root_handle, cx));
    visual_cx.run_until_parked();

    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));

    visual_cx.simulate_mouse_down(reply_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    visual_cx.simulate_mouse_up(reply_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 1: single click on message text with frame between down/up must focus composer"
    );

    // Case 2: Single click on empty space while composer is ALREADY focused must not bounce focus
    // onto ChatView or bust Topbar/Sidebar/StatusBar PaneSlot caches.
    let empty_pos = point(viewport.width * 0.85, viewport.height * 0.20);

    visual_cx.simulate_mouse_move(empty_pos, None, Modifiers::none());
    visual_cx.run_until_parked();

    let (topbar_before, sidebar_before, status_before) = view.read_with(visual_cx, |v, cx| {
        (
            v.topbar_render_count(cx),
            v.sidebar_render_count(cx),
            v.workspace_view()
                .read(cx)
                .status_bar()
                .read(cx)
                .render_count(),
        )
    });

    visual_cx.simulate_mouse_down(empty_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 2: MouseDown in chat must not steal focus from composer"
    );

    visual_cx.simulate_mouse_up(empty_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.update(|w, _| composer_handle.is_focused(w)));

    let (topbar_after, sidebar_after, status_after) = view.read_with(visual_cx, |v, cx| {
        (
            v.topbar_render_count(cx),
            v.sidebar_render_count(cx),
            v.workspace_view()
                .read(cx)
                .status_bar()
                .read(cx)
                .render_count(),
        )
    });

    assert_eq!(
        topbar_after, topbar_before,
        "chat click must keep TopbarView cached"
    );
    assert_eq!(
        sidebar_after, sidebar_before,
        "chat click must keep SidebarView cached"
    );
    assert_eq!(
        status_after, status_before,
        "chat click must keep StatusBar cached"
    );

    // Case 3: MouseDown inside chat + MouseUp outside chat must not trap focus on ChatView.
    visual_cx.simulate_mouse_down(empty_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_up(
        point(px(10.0), px(10.0)),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    assert!(
        !visual_cx.update(|w, cx| chat_view.read(cx).focus_handle(cx).is_focused(w)),
        "Case 3: MouseDown inside chat + MouseUp outside must not trap focus on ChatView"
    );
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 3: composer focus must remain intact when mouse-down in chat is released outside"
    );

    // Case 4: Clicking code block copy button restores focus to composer even when focus was away.
    visual_cx.update(|window, cx| window.focus(&root_handle, cx));
    visual_cx.run_until_parked();

    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));

    let copy_bounds = visual_cx
        .debug_bounds("assistant-cm-a1-code-1-copy")
        .expect("code block copy button bounds");

    visual_cx.simulate_click(copy_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 4: clicking code block copy button must return focus to composer"
    );

    // Case 5: Single click in chat while FindBar is open must return focus to composer and accept
    // typing, while clicking inside FindBar must not bounce focus back to composer.
    let mod_prefix = visual_cx.update(|_w, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd"
        } else {
            "ctrl"
        }
    });

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    visual_cx.run_until_parked();

    assert!(chat_view.read_with(visual_cx, |p, _| p.is_find_open()));
    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));

    let chat_viewport_sel: &'static str =
        Box::leak(format!("chat-view:{}", chat.chat_id.as_str()).into_boxed_str());

    let find_bar_sel: &'static str =
        Box::leak(format!("chat-find-bar:{}", chat.chat_id.as_str()).into_boxed_str());

    let chat_viewport = visual_cx
        .debug_bounds(chat_viewport_sel)
        .expect("non-empty chat viewport bounds");

    let find_bounds = visual_cx
        .debug_bounds(find_bar_sel)
        .expect("non-empty chat FindBar bounds");

    assert!(
        find_bounds.top() >= chat_viewport.top()
            && find_bounds.bottom() <= chat_viewport.bottom()
            && find_bounds.left() >= chat_viewport.left()
            && find_bounds.right() <= chat_viewport.right(),
        "Case 5: FindBar ({find_bounds:?}) must be visible inside non-empty ChatView ({chat_viewport:?})"
    );

    visual_cx.simulate_click(find_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        !visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 5: clicking inside FindBar must not bounce focus back to composer"
    );

    visual_cx.simulate_click(reply_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 5: single clicking chat while FindBar is open must return focus to composer"
    );
    assert!(
        chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "Case 5: single clicking chat should keep FindBar open while returning focus to composer"
    );

    visual_cx.simulate_keystrokes("x");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text_for_test(cx)),
        "x",
        "Case 5: keystrokes after clicking chat with FindBar open must enter composer"
    );

    // Case 6: Clicking blank composer gutter/card area outside TextAreaView focuses composer
    // instead of bouncing focus to MainView.
    let send_bounds = visual_cx
        .debug_bounds("composer-send-btn")
        .expect("composer-send-btn bounds");

    visual_cx.update(|window, cx| window.focus(&root_handle, cx));
    visual_cx.run_until_parked();

    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));

    let composer_gutter = point(send_bounds.right() + px(14.0), send_bounds.center().y);

    visual_cx.simulate_click(composer_gutter, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 6: clicking composer padding/gutter must focus composer input"
    );

    // Case 7: Drag-selecting text and releasing outside ChatView still keeps ChatView focused.
    let drag_start = point(reply_bounds.left() + px(2.0), reply_bounds.center().y);
    let drag_end = point(reply_bounds.right() - px(2.0), reply_bounds.center().y);

    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());

    visual_cx.simulate_mouse_up(
        point(px(10.0), px(10.0)),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|w, cx| chat_view.read(cx).focus_handle(cx).is_focused(w)),
        "Case 7: completing a text drag-selection outside ChatView bounds must keep ChatView focused"
    );
}

#[gpui::test]
async fn switching_to_chat_tab_always_focuses_composer_across_entries(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());
    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());

    let (ws, chat_a, chat_b) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-tab-focus".to_string(),
                Some("TabFocus".to_string()),
                cx,
            )
            .expect("add workspace");

        let a = store
            .create_chat(Some(ws.id.clone()), None, Some("Chat A".to_string()), cx)
            .expect("create chat A");

        let b = store
            .create_chat(Some(ws.id.clone()), None, Some("Chat B".to_string()), cx)
            .expect("create chat B");

        (ws, a, b)
    });

    visual_cx.run_until_parked();

    let composer_handle = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_focus_handle(cx)
    });

    let root_handle = view.read_with(visual_cx, |v, cx| v.focus_handle(cx));

    // Open FindBar on Chat B so we verify switching back to a tab with FindBar open still focuses
    // composer instead of stranding focus.
    let mod_prefix = visual_cx.update(|_w, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd"
        } else {
            "ctrl"
        }
    });

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    visual_cx.run_until_parked();

    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));

    // 1. Clicking Chat A row in Sidebar switches tabs and focuses composer.
    let chat_a_selector: &'static str =
        Box::leak(format!("chat-row:{}", chat_a.chat_id.as_str()).into_boxed_str());

    let chat_a_bounds = visual_cx
        .debug_bounds(chat_a_selector)
        .expect("chat A sidebar row");

    visual_cx.simulate_click(chat_a_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "clicking a chat tab in sidebar must focus composer"
    );

    // 2. Clicking Chat B (which still has FindBar open) in Sidebar focuses composer.
    let chat_b_selector: &'static str =
        Box::leak(format!("chat-row:{}", chat_b.chat_id.as_str()).into_boxed_str());

    let chat_b_bounds = visual_cx
        .debug_bounds(chat_b_selector)
        .expect("chat B sidebar row");

    visual_cx.simulate_click(chat_b_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "switching to a chat tab with FindBar open must focus composer"
    );

    // 3. Clicking the already-active chat tab in Sidebar restores composer focus when focus was
    //    away, and preserves sibling caches when composer is already focused.
    visual_cx.update(|w, cx| w.focus(&root_handle, cx));
    visual_cx.run_until_parked();

    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));

    visual_cx.simulate_click(chat_b_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "re-clicking the active chat tab in sidebar must focus composer"
    );

    let (topbar_before, status_before) = view.read_with(visual_cx, |v, cx| {
        (
            v.topbar_render_count(cx),
            v.workspace_view()
                .read(cx)
                .status_bar()
                .read(cx)
                .render_count(),
        )
    });

    visual_cx.simulate_click(chat_b_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    let (topbar_after, status_after) = view.read_with(visual_cx, |v, cx| {
        (
            v.topbar_render_count(cx),
            v.workspace_view()
                .read(cx)
                .status_bar()
                .read(cx)
                .render_count(),
        )
    });

    assert_eq!(
        topbar_after, topbar_before,
        "re-clicking active chat tab when composer is already focused must keep TopbarView cached"
    );
    assert_eq!(
        status_after, status_before,
        "re-clicking active chat tab when composer is already focused must keep StatusBar cached"
    );

    // 4. Switching to Feed and returning to the same Chat B tab must focus composer.
    store.update(visual_cx, |store, cx| {
        store.set_surface(ActiveSurface::Feed, cx);
    });

    visual_cx.run_until_parked();

    visual_cx.update(|w, cx| w.focus(&root_handle, cx));
    visual_cx.run_until_parked();

    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));

    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "returning from Feed to the active chat tab must focus composer"
    );

    // 5. Switching from a terminal tab back to a chat tab must focus composer.
    let term = store.update(visual_cx, |store, cx| {
        store
            .create_terminal_tab(Some(ws.id.clone()), None, None, cx)
            .expect("create workspace terminal")
    });

    visual_cx.run_until_parked();

    visual_cx.update(|w, cx| w.focus(&root_handle, cx));
    visual_cx.run_until_parked();

    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));

    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_a.chat_id, cx);
    });

    visual_cx.run_until_parked();

    let _ = term;

    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "switching from a terminal tab to a chat tab must focus composer"
    );

    // 6. Selecting a chat tab while dismissing a modal (e.g. QuickSearch) must focus composer
    //    instead of stranding focus on MainView.
    overlays.update(visual_cx, |o, cx| o.open_quick_search(cx));
    visual_cx.run_until_parked();

    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));

    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });

    overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));
    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "closing QuickSearch after selecting a chat tab must focus composer"
    );

    // 7. Cmd/Ctrl+2 targets the already-active Chat B tab (index 1 after newest Terminal tab)
    //    and restores composer focus when focus was away; Ctrl+Tab switches to Chat A and focuses
    //    composer too.
    visual_cx.update(|w, cx| w.focus(&root_handle, cx));
    visual_cx.run_until_parked();

    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-2"));
    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_b.chat_id.clone())
    );
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "SelectTab shortcut targeting an active chat tab must focus composer"
    );

    visual_cx.update(|w, cx| w.focus(&root_handle, cx));
    visual_cx.run_until_parked();

    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));

    visual_cx.simulate_keystrokes("ctrl-tab");
    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_a.chat_id.clone())
    );
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Ctrl+Tab switching to another chat tab must focus composer"
    );
}

#[gpui::test]
async fn side_chat_send_message_lays_out_transcript_and_does_not_panic_in_scrollbar(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let main_chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-side-chat-send-test".to_string(),
                Some("SideSend".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id.clone()), None, Some("Main Chat".to_string()), cx)
            .expect("main_chat")
    });

    store.update(visual_cx, |store, cx| {
        store.toggle_right_panel(&main_chat.chat_id, cx);
    });

    let _side = store
        .update(visual_cx, |store, cx| {
            store.create_side_chat(&main_chat.chat_id, Some("Side".to_string()), cx)
        })
        .await
        .expect("create side chat");

    visual_cx.run_until_parked();

    // Let the right sidebar open spring settle so the transcript stage is fully visible.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(600));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let right_sidebar = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).right_sidebar().clone()
    });

    let (side_chat_view, side_input_focus) = right_sidebar.read_with(visual_cx, |panel, cx| {
        (
            panel
                .active_side_chat_view_for_test(cx)
                .expect("active side chat view"),
            panel
                .active_side_chat_focus_handle_for_test(cx)
                .expect("active side chat focus handle"),
        )
    });

    // Regression: SideChatPane's wrapper around ChatTranscriptHost::render_stage lacked
    // flex-col, collapsing the ChatView and its ListScrollbarView to 0px height and causing
    // Scrollbar to panic with `clamp(28.0, 1.0)` as soon as a message was sent.
    visual_cx.update(|window, cx| {
        window.focus(&side_input_focus, cx);
    });

    visual_cx.run_until_parked();

    // 1. Push enough optimistic user messages to overflow the transcript scrollbar and verify
    //    both that the list viewport fills the stage (not 0px) and that Scrollbar renders safely.
    side_chat_view.update(visual_cx, |view, cx| {
        for idx in 0..12 {
            view.push_optimistic_user_message(
                format!("Side chat test message {idx}\nline 2\nline 3\nline 4"),
                None,
                cx,
            );
        }
    });

    visual_cx.run_until_parked();

    let viewport_height_after =
        side_chat_view.read_with(visual_cx, |v, _| f32::from(v.viewport_bounds().size.height));

    assert!(
        viewport_height_after > 100.0,
        "side chat transcript viewport must fill the right sidebar stage after sending messages (got {viewport_height_after}px)"
    );

    // 2. Typing into the side-chat composer and clicking Send must also succeed without panicking.
    visual_cx.simulate_keystrokes("hello side chat");
    visual_cx.run_until_parked();

    let send_bounds = visual_cx
        .debug_bounds("side-chat-composer-send")
        .expect("side-chat-composer-send must be visible");

    visual_cx.simulate_click(send_bounds.center(), Modifiers::default());
    visual_cx.run_until_parked();
}

#[gpui::test]
async fn side_chat_composer_centers_single_line_input_and_aligns_multiline_send_button(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let main_chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-side-chat-composer-align-test".to_string(),
                Some("SideAlign".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id.clone()), None, Some("Main Chat".to_string()), cx)
            .expect("main_chat")
    });

    store.update(visual_cx, |store, cx| {
        store.toggle_right_panel(&main_chat.chat_id, cx);
    });

    let _side = store
        .update(visual_cx, |store, cx| {
            store.create_side_chat(&main_chat.chat_id, Some("Side".to_string()), cx)
        })
        .await
        .expect("create side chat");

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(600));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let right_sidebar = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).right_sidebar().clone()
    });

    let (side_input, side_input_focus) = right_sidebar.read_with(visual_cx, |panel, cx| {
        (
            panel
                .active_side_chat_input_for_test(cx)
                .expect("active side chat input"),
            panel
                .active_side_chat_focus_handle_for_test(cx)
                .expect("active side chat focus handle"),
        )
    });

    let assert_single_line_centered = |visual_cx: &mut VisualTestContext, stage: &str| {
        let box_bounds = visual_cx
            .debug_bounds("side-chat-composer-box")
            .expect("side-chat-composer-box bounds");

        let send_bounds = visual_cx
            .debug_bounds("side-chat-composer-send")
            .expect("side-chat-composer-send bounds");

        let text_bounds = side_input
            .read_with(visual_cx, |input, _| input.text_bounds())
            .expect("side chat input text bounds");

        let text_top_gap = f32::from(text_bounds.top() - box_bounds.top());
        let text_bottom_gap = f32::from(box_bounds.bottom() - text_bounds.bottom());
        let btn_top_gap = f32::from(send_bounds.top() - box_bounds.top());
        let btn_bottom_gap = f32::from(box_bounds.bottom() - send_bounds.bottom());

        assert!(
            (text_top_gap - text_bottom_gap).abs() <= 0.5,
            "{stage}: single-line text must be vertically centered in composer box (top={text_top_gap}, bottom={text_bottom_gap})"
        );
        assert!(
            (btn_top_gap - btn_bottom_gap).abs() <= 0.5,
            "{stage}: send button must be vertically centered on single line (top={btn_top_gap}, bottom={btn_bottom_gap})"
        );
        assert!(
            (f32::from(text_bounds.center().y) - f32::from(send_bounds.center().y)).abs() <= 0.5,
            "{stage}: text center ({}) must align with send button center ({})",
            f32::from(text_bounds.center().y),
            f32::from(send_bounds.center().y)
        );
    };

    // 1. Default empty/placeholder single-line state.
    assert_single_line_centered(visual_cx, "empty placeholder");

    // 2. Focused single-line input state.
    visual_cx.update(|window, cx| {
        window.focus(&side_input_focus, cx);
    });

    visual_cx.run_until_parked();

    visual_cx.simulate_input("single line prompt");
    visual_cx.run_until_parked();

    assert_single_line_centered(visual_cx, "single line text");

    let single_box_bounds = visual_cx
        .debug_bounds("side-chat-composer-box")
        .expect("single-line composer box bounds");

    let single_send_bounds = visual_cx
        .debug_bounds("side-chat-composer-send")
        .expect("single-line send bounds");

    let single_btn_bottom_gap = f32::from(single_box_bounds.bottom() - single_send_bounds.bottom());

    // 3. Multi-line expansion keeps the send button anchored at bottom-right and aligned with the last line.
    visual_cx.simulate_keystrokes("shift-enter");
    visual_cx.simulate_input("line 2");
    visual_cx.simulate_keystrokes("shift-enter");
    visual_cx.simulate_input("line 3");
    visual_cx.run_until_parked();

    let multi_box_bounds = visual_cx
        .debug_bounds("side-chat-composer-box")
        .expect("multi-line composer box bounds");

    let multi_send_bounds = visual_cx
        .debug_bounds("side-chat-composer-send")
        .expect("multi-line send bounds");

    let multi_text_bounds = side_input
        .read_with(visual_cx, |input, _| input.text_bounds())
        .expect("multi-line input text bounds");

    assert!(
        f32::from(multi_text_bounds.size.height) >= 58.0,
        "3 lines of text should grow text height to ~60px, got {}",
        f32::from(multi_text_bounds.size.height)
    );
    assert!(
        f32::from(multi_box_bounds.size.height) > f32::from(single_box_bounds.size.height) + 35.0,
        "composer box should expand for 3 lines"
    );

    let multi_btn_bottom_gap = f32::from(multi_box_bounds.bottom() - multi_send_bounds.bottom());

    assert!(
        (multi_btn_bottom_gap - single_btn_bottom_gap).abs() <= 0.5,
        "send button must keep bottom inset across multi-line expansion (single={single_btn_bottom_gap}, multi={multi_btn_bottom_gap})"
    );

    let last_line_center_y = f32::from(multi_text_bounds.bottom()) - 10.0;

    assert!(
        (f32::from(multi_send_bounds.center().y) - last_line_center_y).abs() <= 0.5,
        "send button center ({}) must align with last text line center ({last_line_center_y})",
        f32::from(multi_send_bounds.center().y)
    );
}

#[gpui::test]
async fn empty_chat_tab_shows_close_button_disables_archive_menu_and_switches_on_content(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (ws, empty_chat, empty_to_close) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-empty-chat-archive-guard".to_string(),
                Some("ArchiveGuard".to_string()),
                cx,
            )
            .expect("add workspace");

        let empty_chat = store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("create empty chat");

        let empty_to_close = store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("create second empty chat");

        (ws, empty_chat, empty_to_close)
    });

    visual_cx.run_until_parked();

    let empty_row_sel: &'static str =
        Box::leak(format!("chat-row:{}", empty_chat.chat_id.as_str()).into_boxed_str());

    let empty_close_sel: &'static str =
        Box::leak(format!("chat-row-close:{}", empty_chat.chat_id.as_str()).into_boxed_str());

    let empty_archive_sel: &'static str =
        Box::leak(format!("chat-row-archive:{}", empty_chat.chat_id.as_str()).into_boxed_str());

    let second_close_sel: &'static str =
        Box::leak(format!("chat-row-close:{}", empty_to_close.chat_id.as_str()).into_boxed_str());

    let second_archive_sel: &'static str =
        Box::leak(format!("chat-row-archive:{}", empty_to_close.chat_id.as_str()).into_boxed_str());

    // 1. Empty chat tabs render Close button instead of Archive button.
    assert!(
        visual_cx.debug_bounds(empty_close_sel).is_some(),
        "empty chat tab must show Close button"
    );
    assert!(
        visual_cx.debug_bounds(empty_archive_sel).is_none(),
        "empty chat tab must not show Archive button"
    );
    assert!(visual_cx.debug_bounds(second_close_sel).is_some());
    assert!(visual_cx.debug_bounds(second_archive_sel).is_none());

    // 2. Clicking the Close button on an empty chat tab closes it.
    click_debug(visual_cx, second_close_sel);

    store.read_with(visual_cx, |store, _| {
        assert!(
            !store
                .chats()
                .iter()
                .any(|c| c.chat_id == empty_to_close.chat_id),
            "clicking Close on empty chat tab must close it"
        );
    });

    // 3. Right-click context menu on an empty chat tab renders Archive as disabled.
    let empty_row = visual_cx
        .debug_bounds(empty_row_sel)
        .expect("empty chat row");

    visual_cx.simulate_mouse_down(empty_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(empty_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("sidebar-chat-menu-archive")
            .is_some(),
        "Archive item should still appear in context menu"
    );

    click_debug(visual_cx, "sidebar-chat-menu-archive");

    store.read_with(visual_cx, |store, _| {
        assert!(
            store
                .chats()
                .iter()
                .any(|c| c.chat_id == empty_chat.chat_id),
            "clicking disabled Archive menu item on an empty chat must not archive it"
        );
    });

    // Dismiss the open menu before updating content state.
    visual_cx.simulate_mouse_down(
        point(px(600.0), px(400.0)),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        point(px(600.0), px(400.0)),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    // 4. Once the chat gains content, the tab button switches from Close to Archive.
    store.update(visual_cx, |store, cx| {
        store.sync_chat_updated_at(&empty_chat.chat_id, now_ms(), cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds(empty_archive_sel).is_some(),
        "chat with content must show Archive button"
    );
    assert!(
        visual_cx.debug_bounds(empty_close_sel).is_none(),
        "chat with content must replace Close button with Archive button"
    );

    // 5. Clearing activity back to empty reverts the tab button back to Close.
    store.update(visual_cx, |store, cx| {
        store.clear_chat_last_activity(&empty_chat.chat_id, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds(empty_close_sel).is_some(),
        "clearing chat activity back to empty must restore Close button"
    );
    assert!(
        visual_cx.debug_bounds(empty_archive_sel).is_none(),
        "clearing chat activity back to empty must hide Archive button"
    );

    // 6. Giving it content again enables the context menu Archive item and archives the chat.
    store.update(visual_cx, |store, cx| {
        store.sync_chat_updated_at(&empty_chat.chat_id, now_ms(), cx);
    });

    visual_cx.run_until_parked();

    let populated_row = visual_cx
        .debug_bounds(empty_row_sel)
        .expect("populated chat row");

    visual_cx.simulate_mouse_down(
        populated_row.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        populated_row.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    click_debug(visual_cx, "sidebar-chat-menu-archive");

    store.read_with(visual_cx, |store, _| {
        assert!(
            !store
                .chats()
                .iter()
                .any(|c| c.chat_id == empty_chat.chat_id),
            "Archive menu item must archive chat once it has content"
        );
    });

    let history = bridge
        .list_workspace_chat_history(&ws.id)
        .await
        .expect("history records");

    let archived = history
        .iter()
        .find(|r| r.chat_id == empty_chat.chat_id)
        .expect("archived chat persisted in SQLite");

    assert_eq!(archived.lifecycle, ChatLifecycle::Archived);
    assert!(
        history.iter().all(|r| r.chat_id != empty_to_close.chat_id),
        "closing an unpersisted empty chat tab must leave zero rows in SQLite history"
    );
}

#[gpui::test]
async fn create_local_chat_defers_sqlite_persistence_until_session_or_dependent_write(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let ws_dir = TempDir::new().expect("workspace dir");

    let bridge =
        AppRuntime::open_in_memory_with_factory(temp_dir.path(), Some(mock_streaming_factory()))
            .expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (ws, chat_close, chat_drawer, chat_send) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                ws_dir.path().to_string_lossy().to_string(),
                Some("LazyPersist".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_close = store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("chat_close");

        let chat_drawer = store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("chat_drawer");

        let chat_send = store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("chat_send");

        (ws, chat_close, chat_drawer, chat_send)
    });

    visual_cx.run_until_parked();

    // 1. Newly created empty local chats must NOT write any rows into SQLite `chats`.
    assert!(
        bridge
            .list_workspace_chat_history(&ws.id)
            .await
            .expect("history before writes")
            .is_empty(),
        "create_local_chat must not immediately insert a row into SQLite"
    );

    // 2. Metadata mutations (rename, pin, hibernate/resume) stay in memory without creating a DB row.
    store.update(visual_cx, |store, cx| {
        store
            .rename_chat(&chat_send.chat_id, Some("Draft Custom Title"), cx)
            .expect("rename unpersisted chat");

        store
            .set_chat_pinned(&chat_send.chat_id, true, cx)
            .expect("pin unpersisted chat");

        store.hibernate_chat(&chat_close.chat_id, cx);
        store.resume_chat(&chat_close.chat_id, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        bridge
            .list_workspace_chat_history(&ws.id)
            .await
            .expect("history after metadata mutations")
            .is_empty(),
        "metadata mutations on an empty local chat must not create a SQLite row"
    );

    // 3. Closing an unpersisted empty chat removes it from memory without touching SQLite.
    store.update(visual_cx, |store, cx| {
        store
            .close_chat_tab(&chat_close.chat_id, cx)
            .expect("close unpersisted chat");
    });

    visual_cx.run_until_parked();

    assert!(
        bridge
            .list_workspace_chat_history(&ws.id)
            .await
            .expect("history after closing unpersisted chat")
            .is_empty(),
        "closing an unpersisted empty chat must not leave a Closed row in SQLite"
    );

    // 4. Opening a bound terminal drawer materializes its owning chat first (FK-safe).
    let drawer = store.update(visual_cx, |store, cx| {
        store
            .open_or_create_chat_drawer(&chat_drawer.chat_id, cx)
            .expect("open drawer on unpersisted chat")
    });

    visual_cx.run_until_parked();

    bridge.flush_db().await;

    let drawer_chat_id = chat_drawer.chat_id.clone();
    let drawer_id = drawer.id.clone();

    let (drawer_chat_row, drawer_term_row) = bridge
        .db_for_test()
        .read(move |db| Ok((db.get_chat(&drawer_chat_id)?, db.get_terminal(&drawer_id)?)))
        .await
        .expect("query drawer chat and terminal");

    assert!(
        drawer_chat_row.is_some(),
        "opening a bound terminal drawer must materialize its chat row first"
    );
    assert!(
        drawer_term_row.is_some(),
        "bound terminal drawer must persist cleanly with foreign key intact"
    );

    // 5. Sending the first prompt materializes the chat preserving pre-start rename & pin.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_send.chat_id, cx);
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Persist me now", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.chats()
                    .iter()
                    .find(|c| c.chat_id == chat_send.chat_id)
                    .is_some_and(|c| c.phase == ChatPhase::Ready)
            })
        })
        .await,
        "first prompt must start session and settle cleanly"
    );

    bridge.flush_db().await;

    let send_id = chat_send.chat_id.clone();

    let persisted_send = bridge
        .db_for_test()
        .read(move |db| db.get_chat(&send_id))
        .await
        .expect("read materialized chat")
        .expect("chat must exist in SQLite after first prompt");

    assert_eq!(persisted_send.effective_title(), "Draft Custom Title");
    assert!(persisted_send.pinned);
    assert!(persisted_send.last_activity_at_ms.is_some());

    // 6. Resetting via `/new` keeps the fresh replacement chat unpersisted in SQLite.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/new", window, cx);
        composer.submit_current(window, cx);
    });

    visual_cx.run_until_parked();

    let reset_chat_id = store
        .read_with(visual_cx, |s, _| s.active_chat_id().cloned())
        .expect("replacement chat after /new");

    assert_ne!(reset_chat_id, chat_send.chat_id);

    bridge.flush_db().await;

    let reset_check_id = reset_chat_id.clone();

    let reset_row = bridge
        .db_for_test()
        .read(move |db| db.get_chat(&reset_check_id))
        .await
        .expect("read reset chat");

    assert!(
        reset_row.is_none(),
        "replacement empty chat from /new must stay unpersisted until used"
    );
}

#[gpui::test]
async fn composer_persists_and_restores_multi_tab_drafts_with_media_and_refs_across_restart(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let ws_dir = TempDir::new().expect("workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open disk bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (chat_a, chat_b) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                ws_dir.path().to_string_lossy().to_string(),
                Some("DraftPersist".to_string()),
                cx,
            )
            .expect("add workspace");

        let a = store
            .create_chat(Some(ws.id.clone()), None, Some("Tab A".to_string()), cx)
            .expect("create chat A");

        let b = store
            .create_chat(Some(ws.id.clone()), None, Some("Tab B".to_string()), cx)
            .expect("create chat B");

        store.select_chat(&a.chat_id, cx);

        (a, b)
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let rev_before = store.read_with(visual_cx, |s, _| {
        (
            s.data_revision(),
            s.settings_revision(),
            s.chats_catalog_revision(),
            s.feed_revision(),
        )
    });

    let file_ref = FileReference {
        relative_path: "src/auth.rs".to_string(),
        absolute_path: ws_dir
            .path()
            .join("src/auth.rs")
            .to_string_lossy()
            .to_string(),
        reference_type: FileReferenceType::File,
    };

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Refactor auth pipeline", window, cx);
        composer.attach_image_for_test(TINY_PNG.to_vec(), "image/png", cx);
        composer.add_file_reference(file_ref.clone(), Some(window), cx);
    });

    visual_cx.run_until_parked();

    // Persisting drafts must never bump AppState UI revisions (zero extra redraws while typing).
    let rev_after = store.read_with(visual_cx, |s, _| {
        (
            s.data_revision(),
            s.settings_revision(),
            s.chats_catalog_revision(),
            s.feed_revision(),
        )
    });

    assert_eq!(
        rev_before, rev_after,
        "saving composer drafts must not bump AppState revision counters"
    );

    // Switch to Tab B (flushing Tab A immediately) and type a fresh draft without waiting for debounce.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });

    visual_cx.run_until_parked();

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Follow up on benchmarks", window, cx);
    });

    // Immediately flush (simulating window close / quit / update restart before debounce fires).
    view.update(visual_cx, |main_view, cx| {
        main_view.flush_pending_drafts(cx);
    });

    bridge.shutdown().await;

    // Reopen SQLite + BlobStore from disk to verify cross-restart recovery and blob GC protection.
    let reopened = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("reopen disk bridge");

    let prune_before = reopened
        .prune_orphan_blobs()
        .await
        .expect("prune blobs with active draft");

    assert_eq!(
        prune_before.pruned_count, 0,
        "draft image blob must be protected by transcript_media_refs across restarts"
    );

    let (reopened_view, reopened_cx) = mount_main_view(reopened.clone(), cx);

    wait_for_runtime(&reopened, reopened_cx).await;

    let reopened_store = reopened_view.read_with(reopened_cx, |v, _| v.state().clone());

    let reopened_composer = reopened_view.read_with(reopened_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    // Active Tab B's draft is restored immediately on startup.
    assert_eq!(
        reopened_store.read_with(reopened_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_b.chat_id.clone())
    );
    assert_eq!(
        reopened_composer.read_with(reopened_cx, |c, cx| c.draft_text(cx)),
        "Follow up on benchmarks"
    );

    // Switching to Tab A restores its text, image attachment, and @ file reference.
    reopened_store.update(reopened_cx, |store, cx| {
        store.select_chat(&chat_a.chat_id, cx);
    });

    reopened_cx.run_until_parked();

    assert_eq!(
        reopened_composer.read_with(reopened_cx, |c, cx| c.draft_text(cx)),
        "Refactor auth pipeline"
    );
    assert_eq!(
        reopened_composer.read_with(reopened_cx, |c, _| c.attachments_len()),
        1
    );
    assert_eq!(
        reopened_composer.read_with(reopened_cx, |c, _| c.references().to_vec()),
        vec![file_ref]
    );

    // Manually clearing Tab B removes its persisted draft immediately.
    reopened_store.update(reopened_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });

    reopened_cx.run_until_parked();

    reopened_composer.update_in(reopened_cx, |composer, window, cx| {
        composer.set_draft_text("", window, cx);
    });

    reopened_cx.run_until_parked();
    reopened.flush_db().await;

    let chat_b_id = chat_b.chat_id.clone();

    assert!(
        reopened
            .db_for_test()
            .read(move |db| db.get_draft(&chat_b_id))
            .await
            .expect("query cleared draft")
            .is_none(),
        "manually clearing composer input must delete the persisted draft"
    );

    // Deleting Tab A removes its draft row and releases its blob reference for pruning.
    reopened_store.update(reopened_cx, |store, cx| {
        store
            .delete_chat(&chat_a.chat_id, cx)
            .expect("delete chat A");
    });

    reopened_cx.run_until_parked();
    reopened.flush_db().await;

    let chat_a_id = chat_a.chat_id.clone();

    assert!(
        reopened
            .db_for_test()
            .read(move |db| db.get_draft(&chat_a_id))
            .await
            .expect("query deleted chat draft")
            .is_none(),
        "deleting a chat must delete its persisted draft"
    );

    let prune_after = reopened
        .prune_orphan_blobs()
        .await
        .expect("prune blobs after chat deletion");

    assert_eq!(
        prune_after.pruned_count, 1,
        "deleting a chat with an unsent image draft must release the image blob for GC"
    );
}

#[gpui::test]
async fn composer_clears_persisted_draft_on_submit_and_preserves_stashed_draft_during_queued_edit(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let ws_dir = TempDir::new().expect("workspace dir");

    let (release_tx, release_rx) = oneshot::channel::<()>();
    let release_signal = Arc::new(Mutex::new(Some(release_rx)));
    let signal_for_factory = Arc::clone(&release_signal);

    struct HoldTurnClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        release_signal: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
    }

    impl TestAgentClient for HoldTurnClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let tx = self.events_tx.clone();
            let signal = Arc::clone(&self.release_signal);

            Box::pin(async move {
                if submission.text == "hold_turn" {
                    let _ = tx.send(ClientEvent::AssistantTextDelta {
                        delta: "holding...".to_string(),
                    });

                    let rx = signal.lock().take();

                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                } else {
                    let _ = tx.send(ClientEvent::AssistantTextDelta {
                        delta: format!("done:{}", submission.text),
                    });
                }

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    let factory = simple_client_factory(move |events_tx| HoldTurnClient {
        events_tx,
        release_signal: Arc::clone(&signal_for_factory),
    });

    let bridge = AppRuntime::open_in_memory_with_factory(temp_dir.path(), Some(factory))
        .expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                ws_dir.path().to_string_lossy().to_string(),
                Some("QueueDraft".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("QueueChat".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    // Start a blocking turn and queue a follow-up item.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("hold_turn", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.chats()
                    .iter()
                    .find(|c| c.chat_id == chat.chat_id)
                    .is_some_and(|c| c.phase == ChatPhase::Prompting)
            })
        })
        .await,
        "initial turn must enter prompting"
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("queued item", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| vcx.debug_bounds("queued-edit:0").is_some()).await,
        "queued item edit button must appear"
    );

    // Type a real unsent draft, then enter queued-prompt edit mode and modify the queued text.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("real unsent draft", window, cx);
    });

    visual_cx.run_until_parked();

    click_debug_no_park(visual_cx, "queued-edit:0");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("queued-editing-banner").is_some()
        })
        .await,
        "composer must enter queued-prompt edit mode"
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("editing queued text", window, cx);
    });

    // Flushing while editing a queued prompt must preserve the stashed real draft, not the queued text.
    view.update(visual_cx, |main_view, cx| {
        main_view.flush_pending_drafts(cx);
    });

    bridge.flush_db().await;

    let chat_id_check = chat.chat_id.clone();

    let saved = bridge
        .db_for_test()
        .read(move |db| db.get_draft(&chat_id_check))
        .await
        .expect("read draft during queued edit")
        .expect("stashed draft must be persisted");

    assert_eq!(saved.text, "real unsent draft");

    // Cancel queued edit, finish turn, submit the real draft, and confirm SQLite draft is cleared.
    click_debug(visual_cx, "queued-editing-cancel");

    let _ = release_tx.send(());

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.chats()
                    .iter()
                    .find(|c| c.chat_id == chat.chat_id)
                    .is_some_and(|c| c.phase == ChatPhase::Ready)
            })
        })
        .await,
        "held turn and queued follow-up must complete"
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.submit_current(window, cx);
    });

    visual_cx.run_until_parked();
    bridge.flush_db().await;

    let chat_id_after = chat.chat_id.clone();

    assert!(
        bridge
            .db_for_test()
            .read(move |db| db.get_draft(&chat_id_after))
            .await
            .expect("read draft after submit")
            .is_none(),
        "submitting a prompt must delete its persisted draft"
    );
}

#[gpui::test]
async fn side_chat_persists_draft_across_restart_and_hands_off_on_promote(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let ws_dir = TempDir::new().expect("workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open disk bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let main_chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                ws_dir.path().to_string_lossy().to_string(),
                Some("SideDraft".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Main".to_string()), cx)
            .expect("main chat")
    });

    let side_1 = store
        .update(visual_cx, |store, cx| {
            store.create_side_chat(&main_chat.chat_id, Some("Side 1".to_string()), cx)
        })
        .await
        .expect("create side 1");

    visual_cx.run_until_parked();

    let right_sidebar = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).right_sidebar().clone()
    });

    let side_1_input = right_sidebar.read_with(visual_cx, |panel, cx| {
        panel
            .active_side_chat_input_for_test(cx)
            .expect("side 1 input")
    });

    side_1_input.update_in(visual_cx, |input, window, cx| {
        input.set_text_and_emit("Side question draft", Some(window), cx);
    });

    let side_2 = store
        .update(visual_cx, |store, cx| {
            store.create_side_chat(&main_chat.chat_id, Some("Side 2".to_string()), cx)
        })
        .await
        .expect("create side 2");

    visual_cx.run_until_parked();

    let side_2_input = right_sidebar.read_with(visual_cx, |panel, cx| {
        panel
            .active_side_chat_input_for_test(cx)
            .expect("side 2 input")
    });

    side_2_input.update_in(visual_cx, |input, window, cx| {
        input.set_text_and_emit("Promote me draft", Some(window), cx);
    });

    // Immediately flush without waiting for debounce and shut down SQLite cleanly.
    view.update(visual_cx, |main_view, cx| {
        main_view.flush_pending_drafts(cx);
    });

    bridge.shutdown().await;

    // Reopen from disk and verify both side-chat drafts recover when opened.
    let reopened = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("reopen disk bridge");

    let (reopened_view, reopened_cx) = mount_main_view(reopened.clone(), cx);

    wait_for_runtime(&reopened, reopened_cx).await;

    let reopened_store = reopened_view.read_with(reopened_cx, |v, _| v.state().clone());

    reopened_store.update(reopened_cx, |store, cx| {
        store.set_right_panel_open(&main_chat.chat_id, true, cx);
    });

    assert!(
        pump_until(reopened_cx, |vcx| {
            reopened_store.read_with(vcx, |s, _| s.right_panel_state(&main_chat.chat_id).hydrated)
        })
        .await,
        "right panel side chats must hydrate from SQLite"
    );

    reopened_store.update(reopened_cx, |store, cx| {
        store.open_side_chat_tab(&main_chat.chat_id, &side_1.chat_id, cx);
    });

    reopened_cx.run_until_parked();

    let reopened_sidebar = reopened_view.read_with(reopened_cx, |v, cx| {
        v.workspace_view().read(cx).right_sidebar().clone()
    });

    let restored_side_1 = reopened_sidebar.read_with(reopened_cx, |panel, cx| {
        panel
            .active_side_chat_input_for_test(cx)
            .expect("restored side 1 input")
            .read(cx)
            .text()
            .to_string()
    });

    assert_eq!(restored_side_1, "Side question draft");

    // Reopen side_2, edit without waiting for debounce, and promote into a main chat tab.
    reopened_store.update(reopened_cx, |store, cx| {
        store.open_side_chat_tab(&main_chat.chat_id, &side_2.chat_id, cx);
    });

    reopened_cx.run_until_parked();

    let reopened_side_2_input = reopened_sidebar.read_with(reopened_cx, |panel, cx| {
        panel
            .active_side_chat_input_for_test(cx)
            .expect("restored side 2 input")
    });

    assert_eq!(
        reopened_side_2_input.read_with(reopened_cx, |input, _| input.text().to_string()),
        "Promote me draft"
    );

    reopened_side_2_input.update_in(reopened_cx, |input, window, cx| {
        input.set_text_and_emit("Promote updated draft", Some(window), cx);
    });

    reopened_cx
        .background_executor
        .advance_clock(Duration::from_millis(600));

    let _ = reopened_cx.update(|window, cx| window.simulate_next_frame(cx));

    reopened_cx.run_until_parked();

    click_debug_no_park(reopened_cx, "side-chat-promote-btn");

    assert!(
        pump_until(reopened_cx, |vcx| {
            reopened_store.read_with(vcx, |s, _| s.active_chat_id() == Some(&side_2.chat_id))
        })
        .await,
        "promoted side chat must become the active main chat"
    );

    reopened_cx.run_until_parked();

    let reopened_composer = reopened_view.read_with(reopened_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    assert_eq!(
        reopened_composer.read_with(reopened_cx, |c, cx| c.draft_text(cx)),
        "Promote updated draft",
        "promoting a side chat must hand off its latest unsent draft to the main composer"
    );

    // Deleting side_1 cleans up its persisted draft in SQLite.
    reopened_store.update(reopened_cx, |store, cx| {
        store.delete_side_chat(&main_chat.chat_id, &side_1.chat_id, cx);
    });

    reopened_cx.run_until_parked();
    reopened.flush_db().await;

    let side_1_id = side_1.chat_id.clone();

    assert!(
        reopened
            .db_for_test()
            .read(move |db| db.get_draft(&side_1_id))
            .await
            .expect("read deleted side chat draft")
            .is_none(),
        "deleting a side chat must delete its persisted draft"
    );
}

#[gpui::test]
async fn update_install_flushes_pending_draft_before_relaunch_hook(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = TempDir::new().expect("workspace dir");
    let install_dir = temp_dir.path().join("install");
    let updates_dir = temp_dir.path().join("updates");

    fs::create_dir_all(&install_dir).expect("create install dir");
    fs::create_dir_all(&updates_dir).expect("create updates dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open disk bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        let placeholder_config = UpdaterRuntimeConfig {
            feed_base_url: "http://127.0.0.1:1".to_string(),
            current_version: "3.0.0".to_string(),
            target_key: "windows-x86_64".to_string(),
            updates_dir: updates_dir.clone(),
            install_dir: Some(install_dir.clone()),
            use_sparkle: false,
            auto_schedule: false,
            quit_on_install: false,
            install_hook: None,
        };

        MainView::new_with_bridge_and_updater_config(
            Instant::now(),
            bridge.clone(),
            placeholder_config,
            window,
            cx,
        )
    });

    wait_for_runtime(&bridge, visual_cx).await;

    let archive_bytes = build_mock_update_zip(b"updated-draft-test-exe");
    let feed_base_url = spawn_mock_update_feed_server("3.0.1", archive_bytes, visual_cx);

    let store = view.read_with(visual_cx, |v, _| v.state().clone());
    let updater = view.read_with(visual_cx, |v, _| v.updater().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                workspace_dir.path().to_string_lossy().to_string(),
                Some("UpdateDraft".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("DraftTab".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let hook_saw_draft = Arc::new(Mutex::new(None::<Option<String>>));
    let hook_capture = Arc::clone(&hook_saw_draft);
    let data_dir_for_hook = temp_dir.path().to_path_buf();
    let chat_id_for_hook = chat.chat_id.clone();

    let real_config = UpdaterRuntimeConfig {
        feed_base_url,
        current_version: "3.0.0".to_string(),
        target_key: "windows-x86_64".to_string(),
        updates_dir,
        install_dir: Some(install_dir),
        use_sparkle: false,
        auto_schedule: false,
        quit_on_install: false,
        install_hook: Some(Arc::new(move |_archive, _target_install| {
            // Inspect SQLite on disk inside the install hook (before cx.quit()) to prove
            // the debounced draft was already flushed before relaunch starts.
            let reopened = AppRuntime::open_at(data_dir_for_hook.clone())
                .expect("open disk db inside install hook");

            let hydrated = reopened
                .hydrate_initial_state()
                .expect("hydrate inside install hook");

            let text = hydrated
                .persisted_app_state
                .drafts
                .get(&chat_id_for_hook)
                .map(|draft| draft.text.clone());

            *hook_capture.lock() = Some(text);

            Ok(())
        })),
    };

    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), real_config, cx);

        controller.check_for_updates(true, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            updater.read_with(vcx, |c, _| c.state().status) == AppUpdateStatus::Available
        })
        .await,
        "update must become available"
    );

    updater.update(visual_cx, |controller, cx| {
        controller.download_update(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            updater.read_with(vcx, |c, _| c.state().status) == AppUpdateStatus::Downloaded
        })
        .await,
        "update must finish downloading"
    );

    // Type a brand-new draft and immediately trigger install_and_restart (debounce has not fired!).
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Last few characters before update", window, cx);
    });

    updater.update(visual_cx, |controller, cx| {
        controller.install_and_restart(cx);
    });

    assert!(
        pump_until(visual_cx, |_| hook_saw_draft.lock().is_some()).await,
        "install hook must execute"
    );

    assert_eq!(
        hook_saw_draft.lock().clone(),
        Some(Some("Last few characters before update".to_string())),
        "clicking Update & Restart must flush pending debounced drafts to SQLite before relaunch"
    );
}

#[gpui::test]
async fn composer_debounced_save_and_missing_blob_pruning(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let ws_dir = TempDir::new().expect("workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open disk bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                ws_dir.path().to_string_lossy().to_string(),
                Some("DebounceDraft".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("AutoSave".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    // 1. Typing text persists automatically once the debounce timer fires (no manual flush).
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Debounced draft text", window, cx);
    });

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(350));

    visual_cx.run_until_parked();
    bridge.flush_db().await;

    let chat_id_check = chat.chat_id.clone();

    let saved = bridge
        .db_for_test()
        .read(move |db| db.get_draft(&chat_id_check))
        .await
        .expect("read debounced draft")
        .expect("debounced draft must be written to SQLite");

    assert_eq!(saved.text, "Debounced draft text");

    // 2. Attach an image, delete the underlying blob file on disk before reopening, and verify
    //    rehydration gracefully prunes the missing attachment while keeping the draft text.
    composer.update_in(visual_cx, |composer, _window, cx| {
        composer.attach_image_for_test(TINY_PNG.to_vec(), "image/png", cx);
    });

    visual_cx.run_until_parked();
    bridge.shutdown().await;

    let blobs_dir = temp_dir.path().join("blobs");

    if blobs_dir.exists() {
        fs::remove_dir_all(&blobs_dir).expect("remove blobs dir to simulate missing media");
    }

    let reopened = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("reopen disk bridge");

    let (reopened_view, reopened_cx) = mount_main_view(reopened.clone(), cx);

    wait_for_runtime(&reopened, reopened_cx).await;

    let reopened_composer = reopened_view.read_with(reopened_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    assert!(
        pump_until(reopened_cx, |vcx| {
            reopened_composer.read_with(vcx, |c, _| c.attachments_len() == 0)
        })
        .await,
        "missing draft image blobs must be pruned from composer after restart"
    );

    assert_eq!(
        reopened_composer.read_with(reopened_cx, |c, cx| c.draft_text(cx)),
        "Debounced draft text"
    );

    reopened.flush_db().await;

    let chat_id_after = chat.chat_id.clone();

    let cleaned = reopened
        .db_for_test()
        .read(move |db| db.get_draft(&chat_id_after))
        .await
        .expect("read cleaned draft")
        .expect("draft text must remain after pruning missing blob");

    assert_eq!(cleaned.text, "Debounced draft text");
    assert!(cleaned.attachments.is_empty());
}

#[gpui::test]
async fn right_sidebar_shortcuts_toggle_focus_ask_in_side_and_selection_menu(
    cx: &mut TestAppContext,
) {
    // 1. Default right-sidebar shortcuts resolve cleanly with zero conflicts on all OSes.
    let defaults = BTreeMap::new();

    for os in [
        OperatingSystem::Mac,
        OperatingSystem::Windows,
        OperatingSystem::Linux,
    ] {
        assert_eq!(
            resolve_shortcut_for_os(ACTION_NAV_TOGGLE_RIGHT_SIDEBAR, &defaults, os).as_deref(),
            Some("secondary-shift-b")
        );
        assert_eq!(
            resolve_shortcut_for_os(ACTION_CHAT_FOCUS_OR_QUOTE_SIDE, &defaults, os).as_deref(),
            Some("secondary-e")
        );
        assert!(
            find_shortcut_conflicts(&defaults, os).is_empty(),
            "default shortcuts must have zero conflicts on {os:?}"
        );
    }

    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());
    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());
    let sidebar = view.read_with(visual_cx, |v, _| v.sidebar().clone());

    let main_chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-right-shortcuts-test".to_string(),
                Some("SideShortcuts".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Main Chat".to_string()), cx)
            .expect("main_chat")
    });

    visual_cx.run_until_parked();

    let mod_prefix = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    };

    let composer_focus = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_focus_handle(cx)
    });

    let right_sidebar = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).right_sidebar().clone()
    });

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("main chat view")
    });

    // Populate a transcript message in the main chat so we can test text selection later.
    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: main_chat.chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("u1"),
                        turn: 1,
                        text: "Explain ownership".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1_000,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("a1"),
                        turn: 1,
                        text: "Ownership keeps memory safe without a garbage collector."
                            .to_string(),
                        streaming: false,
                        images: None,
                        async_questions: None,
                        created_at_ms: 2_000,
                    })),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Main Chat".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    // 2. Ctrl/Cmd+Shift+B on a fresh chat opens the right sidebar without auto-creating an
    //    empty side chat record and without bumping data_revision.
    let data_rev_before = store.read_with(visual_cx, |s, _| s.data_revision());

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-shift-b"));
    visual_cx.run_until_parked();

    assert!(
        store.read_with(visual_cx, |s, _| s.is_right_panel_open(&main_chat.chat_id)),
        "secondary-shift-b must open the right sidebar"
    );
    assert!(
        store.read_with(visual_cx, |s, _| {
            s.right_panel_state(&main_chat.chat_id)
                .side_chats
                .is_empty()
        }),
        "Option A: opening empty right sidebar via secondary-shift-b must not auto-create an empty side chat"
    );
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.data_revision()),
        data_rev_before,
        "toggling right sidebar must not bump data_revision"
    );

    // Once the window is in keyboard input modality, subsequent keyboard toggles must cause
    // zero SidebarView redraws (isolated to right_panel_revision).
    let sidebar_renders_before_close = sidebar.read_with(visual_cx, |s, _| s.render_count());

    // Pressing secondary-shift-b again closes the right sidebar and focuses the main composer.
    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-shift-b"));
    visual_cx.run_until_parked();

    assert!(
        !store.read_with(visual_cx, |s, _| s.is_right_panel_open(&main_chat.chat_id)),
        "second secondary-shift-b must close the right sidebar"
    );
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        sidebar_renders_before_close,
        "closing right sidebar via shortcut must not redraw SidebarView"
    );
    assert!(
        visual_cx.update(|window, _| composer_focus.is_focused(window)),
        "closing right sidebar via shortcut must return focus to main composer"
    );

    // 3. Ctrl/Cmd+E with no selection opens the right sidebar, creates a side chat tab, and
    //    focuses the side chat input.
    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-e"));

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.is_right_panel_open(&main_chat.chat_id)
                    && s.right_panel_state(&main_chat.chat_id)
                        .active_side_chat_id()
                        .is_some()
            })
        })
        .await,
        "secondary-e must open right sidebar and create an active side chat tab"
    );

    visual_cx.run_until_parked();

    let side_input_focus = right_sidebar.read_with(visual_cx, |panel, cx| {
        panel
            .active_side_chat_focus_handle_for_test(cx)
            .expect("active side chat focus handle")
    });

    let side_input = right_sidebar.read_with(visual_cx, |panel, cx| {
        panel
            .active_side_chat_input_for_test(cx)
            .expect("active side chat input")
    });

    assert!(
        visual_cx.update(|window, _| side_input_focus.is_focused(window)),
        "secondary-e must focus the side chat input"
    );

    // 4. With an active side tab: secondary-shift-b closes and returns focus to main composer;
    //    pressing it again reopens and automatically focuses the active side chat input.
    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-shift-b"));
    visual_cx.run_until_parked();

    assert!(
        !store.read_with(visual_cx, |s, _| s.is_right_panel_open(&main_chat.chat_id)),
        "secondary-shift-b must close the right sidebar from inside the side input"
    );
    assert!(
        visual_cx.update(|window, _| composer_focus.is_focused(window)),
        "closing right sidebar while side input is focused must immediately focus main composer"
    );

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-shift-b"));
    visual_cx.run_until_parked();

    assert!(
        store.read_with(visual_cx, |s, _| s.is_right_panel_open(&main_chat.chat_id)),
        "secondary-shift-b must reopen the right sidebar"
    );
    assert!(
        visual_cx.update(|window, _| side_input_focus.is_focused(window)),
        "reopening right sidebar with an active side tab must focus the side chat input"
    );

    // Close right sidebar before testing selection quoting via shortcut and menus.
    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-shift-b"));
    visual_cx.run_until_parked();

    assert!(!store.read_with(visual_cx, |s, _| s.is_right_panel_open(&main_chat.chat_id)));

    // 5. Drag-selecting text in main ChatView shows selection-menu-ask-in-side alongside Quote;
    //    pressing secondary-e expands right sidebar, quotes the selection, clears floating menu,
    //    and focuses side input.
    let seg_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 0))
        .expect("agent paragraph bounds");

    let drag_start = point(seg_bounds.left() + px(4.0), seg_bounds.center().y);
    let drag_end = point(seg_bounds.right() - px(4.0), seg_bounds.center().y);

    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("selection-menu-quote").is_some());
    assert!(
        visual_cx
            .debug_bounds("selection-menu-ask-in-side")
            .is_some(),
        "main ChatView selection toolbar must show Side Question button"
    );

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-e"));
    visual_cx.run_until_parked();

    assert!(
        store.read_with(visual_cx, |s, _| s.is_right_panel_open(&main_chat.chat_id)),
        "secondary-e with selection must expand right sidebar"
    );
    assert!(
        visual_cx
            .debug_bounds("transcript-selection-menu")
            .is_none(),
        "secondary-e must clear selection and dismiss floating selection toolbar"
    );

    let draft_after_shortcut = side_input.read_with(visual_cx, |input, _| input.text().to_string());

    assert!(
        draft_after_shortcut.starts_with("> ") && draft_after_shortcut.contains("Ownership"),
        "secondary-e must quote selected text into side chat input: got {draft_after_shortcut:?}"
    );
    assert!(
        visual_cx.update(|window, _| side_input_focus.is_focused(window)),
        "secondary-e with selection must focus side chat input"
    );

    // 6. Clicking selection-menu-ask-in-side appends a blockquote into the side chat input.
    side_input.update_in(visual_cx, |input, window, cx| {
        input.clear(window, cx);
    });

    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    click_debug(visual_cx, "selection-menu-ask-in-side");

    let draft_after_toolbar = side_input.read_with(visual_cx, |input, _| input.text().to_string());

    assert!(
        draft_after_toolbar.starts_with("> ") && draft_after_toolbar.contains("Ownership"),
        "clicking selection-menu-ask-in-side must quote into side input: got {draft_after_toolbar:?}"
    );
    assert!(
        visual_cx.update(|window, _| side_input_focus.is_focused(window)),
        "clicking selection-menu-ask-in-side must focus side input"
    );

    // 7. Right-click selection context menu shows selection-context-ask-in-side and quotes too.
    side_input.update_in(visual_cx, |input, window, cx| {
        input.clear(window, cx);
    });

    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let mid_pos = point(seg_bounds.center().x, seg_bounds.center().y);

    visual_cx.simulate_mouse_down(mid_pos, MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(mid_pos, MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("selection-context-ask-in-side")
            .is_some(),
        "right-click selection context menu must expose Side Question action"
    );

    click_debug(visual_cx, "selection-context-ask-in-side");

    let draft_after_context = side_input.read_with(visual_cx, |input, _| input.text().to_string());

    assert!(
        draft_after_context.starts_with("> ") && draft_after_context.contains("Ownership"),
        "clicking selection-context-ask-in-side must quote into side input: got {draft_after_context:?}"
    );

    // 8. Selecting text inside SideChatPane's own ChatView must NOT show selection-menu-ask-in-side.
    let side_chat_view = right_sidebar.read_with(visual_cx, |panel, cx| {
        panel
            .active_side_chat_view_for_test(cx)
            .expect("active side chat view")
    });

    let side_chat_id = store
        .read_with(visual_cx, |s, _| {
            s.right_panel_state(&main_chat.chat_id)
                .active_side_chat_id()
                .cloned()
        })
        .expect("active side chat id");

    // Let SideChatPane finish its initial async Tokio attach before injecting the synthetic
    // snapshot so the background attach response cannot race with the test's drag selection.
    let _ = pump_until(visual_cx, |vcx| {
        side_chat_view.read_with(vcx, |pane, _| {
            pane.cursor().revision > 0 || !pane.items().is_empty()
        })
    })
    .await;

    side_chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: side_chat_id,
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 1,
                    total_items: 1,
                },
                items: vec![TranscriptItem::AssistantMessage(Box::new(
                    AssistantMessageItem {
                        id: TranscriptItemId::from("sa1"),
                        turn: 1,
                        text: "Side reply content for selection check.".to_string(),
                        streaming: false,
                        images: None,
                        async_questions: None,
                        created_at_ms: 3_000,
                    },
                ))],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let side_seg = side_chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(0, 0))
        .expect("side chat paragraph bounds");

    let side_start = point(side_seg.left() + px(4.0), side_seg.center().y);
    let side_end = point(side_seg.right() - px(4.0), side_seg.center().y);

    visual_cx.simulate_mouse_down(side_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(side_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(side_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("selection-menu-quote").is_some());
    assert!(
        visual_cx
            .debug_bounds("selection-menu-ask-in-side")
            .is_none(),
        "SideChatPane transcript selection menu must not show a redundant Side Question button"
    );

    // 9. Blocking modal suppresses both shortcuts, and custom keybinding override takes effect.
    let was_open_before_modal =
        store.read_with(visual_cx, |s, _| s.is_right_panel_open(&main_chat.chat_id));

    overlays.update(visual_cx, |o, cx| o.open_settings(cx));
    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-shift-b"));
    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.is_right_panel_open(&main_chat.chat_id)),
        was_open_before_modal,
        "secondary-shift-b must be ignored while a blocking modal is open"
    );

    overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));
    visual_cx.run_until_parked();

    store.update(visual_cx, |store, cx| {
        store.set_keybinding(
            ACTION_NAV_TOGGLE_RIGHT_SIDEBAR,
            Some("secondary-alt-b".to_string()),
            cx,
        );
    });

    visual_cx.run_until_parked();

    let updated_label = visual_cx.update(|_, cx| {
        shortcut_display_label(ACTION_NAV_TOGGLE_RIGHT_SIDEBAR, cx)
            .expect("overridden right sidebar shortcut label")
    });

    if cfg!(target_os = "macos") {
        assert!(updated_label.contains('⌥') && updated_label.contains('⌘'));
    } else {
        assert_eq!(updated_label.as_ref(), "Ctrl+Alt+B");
    }

    // Old default chord no longer toggles; new custom chord toggles cleanly.
    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-shift-b"));
    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.is_right_panel_open(&main_chat.chat_id)),
        was_open_before_modal
    );

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-alt-b"));
    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.is_right_panel_open(&main_chat.chat_id)),
        !was_open_before_modal,
        "custom keybinding override for nav.toggleRightSidebar must toggle the right sidebar"
    );
}

#[gpui::test]
async fn sidebar_scrollbar_sits_clear_of_rows_reveals_only_on_scroll_and_isolates_sidebar_renders(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, sidebar) =
        view.read_with(visual_cx, |v, _| (v.state().clone(), v.sidebar().clone()));

    let first_chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/sidebar-scrollbar-ws".to_string(),
                Some("Scrollbar Workspace".to_string()),
                cx,
            )
            .expect("add workspace");

        let mut first = None;

        for idx in 0..40 {
            let chat = store
                .create_chat(
                    Some(ws.id.clone()),
                    None,
                    Some(format!("Conversation Session {idx:02}")),
                    cx,
                )
                .expect("create sidebar chat");

            if first.is_none() {
                first = Some(chat);
            }
        }

        first.expect("first chat created")
    });

    visual_cx.run_until_parked();

    let scroll_bounds = visual_cx
        .debug_bounds("sidebar-workspace-scroll")
        .expect("sidebar scroll container bounds");

    let sb_host_bounds = visual_cx
        .debug_bounds("sidebar-scrollbar-host")
        .expect("sidebar scrollbar host bounds");

    assert!(
        sb_host_bounds.size.height > px(50.0),
        "sidebar scrollbar host must fill scroll height, got {sb_host_bounds:?} (scroll={scroll_bounds:?})"
    );

    let row_sel: &'static str =
        Box::leak(format!("chat-row:{}", first_chat.chat_id.as_str()).into_boxed_str());

    let row_bounds = visual_cx
        .debug_bounds(row_sel)
        .expect("chat row bounds rendered");

    let find_sidebar_thumb = |vcx: &mut VisualTestContext| -> Option<(f32, f32, f32, f32)> {
        vcx.update(|window, _| {
            let scale = window.scale_factor();
            let expected_width = 6.0 * scale;
            let track_left = (f32::from(scroll_bounds.right()) - 12.0) * scale;
            let track_right = f32::from(scroll_bounds.right()) * scale + 0.5;
            let track_top = f32::from(scroll_bounds.origin.y) * scale - 0.5;
            let track_bottom = f32::from(scroll_bounds.bottom()) * scale + 0.5;

            window
                .painted_quads()
                .iter()
                .find(|q| {
                    (q.bounds.size.width.0 - expected_width).abs() < 1.0
                        && q.bounds.left().0 >= track_left
                        && q.bounds.right().0 <= track_right
                        && q.bounds.top().0 >= track_top
                        && q.bounds.bottom().0 <= track_bottom
                })
                .and_then(|q| {
                    q.background.as_solid().map(|color| {
                        (
                            q.bounds.left().0,
                            q.bounds.right().0,
                            q.bounds.top().0,
                            color.a,
                        )
                    })
                })
        })
    };

    let advance_frames = |vcx: &mut VisualTestContext, count: usize, step_ms: u64| {
        for _ in 0..count {
            vcx.background_executor
                .advance_clock(Duration::from_millis(step_ms));

            let _ = vcx.update(|window, cx| window.simulate_next_frame(cx));

            vcx.run_until_parked();
        }
    };

    // 1. Scrollbar starts hidden with zero idle frames.
    assert_eq!(find_sidebar_thumb(visual_cx), None);
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    // 2. Sweeping cursor across the sidebar right edge must not pop out the scrollbar or redraw SidebarView.
    let renders_before_sweep = sidebar.read_with(visual_cx, |s, _| s.render_count());
    let right_edge_pos = point(scroll_bounds.right() - px(4.0), scroll_bounds.center().y);

    visual_cx.simulate_mouse_move(right_edge_pos, None, Modifiers::none());
    visual_cx.run_until_parked();

    advance_frames(visual_cx, 4, 50);

    assert_eq!(
        find_sidebar_thumb(visual_cx),
        None,
        "hovering hidden sidebar edge must not reveal the scrollbar"
    );
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        renders_before_sweep,
        "hovering hidden sidebar scrollbar track must not redraw SidebarView"
    );

    // Move cursor back inside the list before scrolling.
    visual_cx.simulate_mouse_move(scroll_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    // 3. Wheel scrolling fades the thumb in smoothly in the right gutter clear of row pills & text.
    visual_cx.simulate_event(ScrollEvent {
        position: scroll_bounds.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-120.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

    let renders_after_scroll_event = sidebar.read_with(visual_cx, |s, _| s.render_count());

    advance_frames(visual_cx, 1, 50);

    let (_, _, _, mid_fade_in) =
        find_sidebar_thumb(visual_cx).expect("sidebar scrollbar should fade in while scrolling");

    advance_frames(visual_cx, 4, 50);

    let (thumb_left, thumb_right, thumb_top_after_wheel, settled_alpha) =
        find_sidebar_thumb(visual_cx).expect("sidebar scrollbar should settle visible");

    let scale = visual_cx.update(|window, _| window.scale_factor());

    assert!(
        mid_fade_in > 0.0 && mid_fade_in < settled_alpha,
        "sidebar scrollbar should ease in smoothly ({mid_fade_in} vs {settled_alpha})"
    );
    assert!(
        thumb_left > f32::from(row_bounds.right()) * scale,
        "scrollbar thumb ({thumb_left}) must sit strictly to the right of sidebar row pill ({})",
        f32::from(row_bounds.right()) * scale
    );
    assert!(
        (thumb_right - (f32::from(scroll_bounds.right()) - 1.0) * scale).abs() < 1.0,
        "scrollbar thumb right edge ({thumb_right}) should hug sidebar right edge with 1px inset ({})",
        (f32::from(scroll_bounds.right()) - 1.0) * scale
    );
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        renders_after_scroll_event,
        "scrollbar fade-in ticks must stay isolated from SidebarView::render"
    );

    // 4. Subsequent wheel scrolling while already visible moves the thumb downward immediately.
    visual_cx.simulate_event(ScrollEvent {
        position: scroll_bounds.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-160.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

    let (_, _, thumb_top_after_second_wheel, _) =
        find_sidebar_thumb(visual_cx).expect("thumb remains visible on continued scroll");

    assert!(
        thumb_top_after_second_wheel > thumb_top_after_wheel,
        "thumb should track scroll offset ({thumb_top_after_second_wheel} > {thumb_top_after_wheel})"
    );

    // 5. After 1s of inactivity, thumb smoothly fades out without re-rendering SidebarView.
    let renders_before_fade_out = sidebar.read_with(visual_cx, |s, _| s.render_count());

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(750));

    visual_cx.run_until_parked();

    assert!(
        find_sidebar_thumb(visual_cx).is_some(),
        "sidebar scrollbar should remain visible before 1s hide delay"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(350));

    visual_cx.run_until_parked();

    advance_frames(visual_cx, 1, 70);

    let (_, _, _, mid_fade_out) =
        find_sidebar_thumb(visual_cx).expect("sidebar scrollbar should fade out smoothly");

    assert!(
        mid_fade_out > 0.0 && mid_fade_out < settled_alpha,
        "sidebar scrollbar should ease out smoothly ({mid_fade_out} vs {settled_alpha})"
    );

    advance_frames(visual_cx, 6, 70);

    assert_eq!(
        find_sidebar_thumb(visual_cx),
        None,
        "sidebar scrollbar must hide completely after fade-out finishes"
    );
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        renders_before_fade_out,
        "scrollbar fade-out ticks must not re-render SidebarView"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    // 6. While visible, hovering holds the scrollbar open and dragging scrolls the sidebar.
    visual_cx.simulate_event(ScrollEvent {
        position: scroll_bounds.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(40.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

    advance_frames(visual_cx, 5, 45);

    let (_, _, visible_thumb_top, _) =
        find_sidebar_thumb(visual_cx).expect("scrollbar visible after wheel scroll");

    let thumb_grab_pos = point(
        scroll_bounds.right() - px(4.0),
        px(visible_thumb_top / scale + 8.0),
    );

    visual_cx.simulate_mouse_move(thumb_grab_pos, None, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(1500));

    visual_cx.run_until_parked();

    assert!(
        find_sidebar_thumb(visual_cx).is_some(),
        "hovering visible sidebar scrollbar must hold it open past 1s"
    );

    let offset_before_drag = sidebar.read_with(visual_cx, |s, _| s.scroll_offset_y());

    visual_cx.simulate_mouse_down(thumb_grab_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_move(
        point(thumb_grab_pos.x, thumb_grab_pos.y + px(80.0)),
        Some(MouseButton::Left),
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_up(
        point(thumb_grab_pos.x, thumb_grab_pos.y + px(80.0)),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    let offset_after_drag = sidebar.read_with(visual_cx, |s, _| s.scroll_offset_y());

    assert!(
        offset_after_drag < offset_before_drag - 10.0,
        "dragging visible sidebar scrollbar thumb must scroll sidebar ({offset_after_drag} < {offset_before_drag})"
    );

    // 7. Under reduce_motion, fade-in and fade-out snap immediately with zero fade frames.
    visual_cx.simulate_mouse_move(scroll_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(1100));

    visual_cx.run_until_parked();

    assert_eq!(
        find_sidebar_thumb(visual_cx),
        None,
        "reduce_motion must snap sidebar scrollbar hidden once 1s delay expires"
    );

    visual_cx.simulate_event(ScrollEvent {
        position: scroll_bounds.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-60.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

    let (_, _, _, snapped_alpha) = find_sidebar_thumb(visual_cx)
        .expect("reduce_motion must snap sidebar scrollbar visible immediately on scroll");

    assert!(
        (snapped_alpha - settled_alpha).abs() < 0.01,
        "reduce_motion should snap straight to full alpha ({snapped_alpha} vs {settled_alpha})"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );
}

#[gpui::test]
async fn background_harness_error_marks_unread_and_clears_when_viewed(cx: &mut TestAppContext) {
    init_test_app(cx);

    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge, cx);
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (bg_chat, active_chat) = store.update(visual_cx, |store, cx| {
        store.set_window_visible(true, cx);
        store.set_window_active(true, cx);

        let ws = store
            .add_workspace(
                "/tmp/error-unread-ws".to_string(),
                Some("ErrorUnreadWS".to_string()),
                cx,
            )
            .expect("add workspace");

        let bg = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Background Chat".to_string()),
                cx,
            )
            .expect("create bg chat");

        let active = store
            .create_chat(Some(ws.id), None, Some("Foreground Chat".to_string()), cx)
            .expect("create active chat");

        (bg, active)
    });

    visual_cx.run_until_parked();

    let unread_of = |chat_id: &ChatId, cx: &VisualTestContext| {
        store
            .read_with(cx, |store, _| {
                store
                    .chats()
                    .iter()
                    .find(|chat| &chat.chat_id == chat_id)
                    .map(|chat| chat.activity.has_unread)
            })
            .expect("chat exists")
    };

    // Foreground error while viewing the active tab stays read.
    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&active_chat.chat_id, ChatPhase::Prompting, cx);
        store.update_chat_phase(&active_chat.chat_id, ChatPhase::Error, cx);
    });

    assert!(!unread_of(&active_chat.chat_id, visual_cx));

    // Background chat error marks unread (blue dot) and clears when selected.
    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::Prompting, cx);
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::Error, cx);
    });

    assert!(unread_of(&bg_chat.chat_id, visual_cx));

    store.update(visual_cx, |store, cx| {
        store.select_chat(&bg_chat.chat_id, cx);
    });

    assert!(!unread_of(&bg_chat.chat_id, visual_cx));

    // Error during startup on a background tab also marks unread.
    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&active_chat.chat_id, ChatPhase::Starting, cx);
        store.update_chat_phase(&active_chat.chat_id, ChatPhase::Error, cx);
    });

    assert!(unread_of(&active_chat.chat_id, visual_cx));

    // Unfocused foreground tab error marks unread and clears on window focus.
    store.update(visual_cx, |store, cx| {
        store.set_window_active(false, cx);
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::Prompting, cx);
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::Error, cx);
    });

    assert!(unread_of(&bg_chat.chat_id, visual_cx));

    store.update(visual_cx, |store, cx| {
        store.set_window_active(true, cx);
    });

    assert!(!unread_of(&bg_chat.chat_id, visual_cx));
}

#[gpui::test]
async fn composer_up_down_recalls_chat_history_preserves_draft_and_avoids_completion_hijack(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open bridge");
    let ws_id = WorkspaceId::from("ws-prompt-history");
    let chat_a_id = ChatId::from("chat-prompt-history-a");
    let chat_b_id = ChatId::from("chat-prompt-history-b");

    // Seed workspace, two persisted chats, and Chat A's transcript in SQLite before mounting.
    {
        let db = bridge.db_for_test();
        let root_path = temp_dir.path().to_string_lossy().to_string();
        let ws_id = ws_id.clone();
        let chat_a_id = chat_a_id.clone();
        let chat_b_id = chat_b_id.clone();

        db.write(move |db| {
            db.upsert_workspace(
                &WorkspaceConfig {
                    id: ws_id.clone(),
                    name: "HistoryWS".to_string(),
                    root_path: root_path.clone(),
                    additional_dirs: Vec::new(),
                    trust_policy: None,
                    default_provider_id: None,
                    workspace_type: WorkspaceType::Standard,
                    bot_id: None,
                    temporary: false,
                    pinned: false,
                    created_at_ms: 1_000,
                    updated_at_ms: 1_000,
                },
                None,
            )?;

            let make_record = |chat_id: ChatId, title: &str, tab_order: i64| ChatRecord {
                chat_id: chat_id.clone(),
                workspace_id: ws_id.clone(),
                provider_id: None,
                provider_type: ProviderType::Claude,
                external_chat_id: ExternalChatId::from(format!("ext-{}", chat_id.as_str())),
                cwd: root_path.clone(),
                title: title.to_string(),
                custom_title: None,
                lifecycle: ChatLifecycle::Open,
                hibernated: false,
                pinned: false,
                chat_type: ChatType::Main,
                parent_chat_id: None,
                forked_from_turn: None,
                forked_from_item_id: None,
                pending_handoff_text: None,
                tab_order,
                last_mode_id: None,
                last_model_id: None,
                last_thought_level: None,
                usage: None,
                plan: Vec::new(),
                backend_meta: Default::default(),
                created_at_ms: 1_000,
                updated_at_ms: 2_000,
                last_activity_at_ms: Some(2_000),
                archived_at_ms: None,
            };

            db.upsert_chat(&make_record(chat_a_id.clone(), "Chat A", 0))?;
            db.upsert_chat(&make_record(chat_b_id, "Chat B", 1))?;

            db.append_transcript_items(
                &chat_a_id,
                0,
                &[
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("hist-u1"),
                        turn: 1,
                        text: "first prompt".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1_000,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("hist-a1"),
                        turn: 1,
                        text: "assistant reply".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: false,
                        created_at_ms: 1_001,
                    })),
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("hist-u2"),
                        turn: 2,
                        text: "multi line\nsecond line".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 2_000,
                    })),
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("hist-u3"),
                        turn: 3,
                        text: "/review".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 3_000,
                    })),
                ],
            )
        })
        .await
        .expect("seed chat A history");
    }

    bridge
        .refresh_initial_hydration_for_test()
        .await
        .expect("refresh hydration");

    let (view, visual_cx) = mount_main_view(bridge, cx);
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    // Select Chat A so ComposerView hydrates its per-chat history from transcript_items.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_a_id, cx);
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            composer.read_with(vcx, |c, _| c.prompt_history_len_for_test() == 3)
        })
        .await,
        "Chat A prompt history should hydrate from SQLite transcript_items"
    );

    // Type an unsent draft and persist it before browsing history.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("unsent draft", window, cx);
        window.focus(&composer.input_focus_handle(cx), cx);
    });

    visual_cx.run_until_parked();

    // 1. First Up recalls "/review" without popping open slash completion.
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/review"
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.completion_item_count()),
        0,
        "recalling a slash prompt from history must not open completion popup"
    );

    // 2. Second Up recalls multiline prompt (cursor placed at start -> next Up skips immediately).
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "multi line\nsecond line"
    );

    // 3. Third Up immediately steps to "first prompt" in a single tap.
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "first prompt"
    );

    // 4. Down steps forward back through history and finally restores the stashed draft.
    visual_cx.simulate_keystrokes("down");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "multi line\nsecond line"
    );

    visual_cx.simulate_keystrokes("down");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/review"
    );

    visual_cx.simulate_keystrokes("down");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "unsent draft"
    );

    // 5. Switching tabs while browsing history unmodified must preserve Chat A's real draft
    //    and keep Chat B's history isolated.
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/review"
    );

    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_b_id, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "",
        "Chat B starts empty"
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        window.focus(&composer.input_focus_handle(cx), cx);
    });

    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "",
        "Chat B has no history of its own and must not leak Chat A history"
    );

    // Optimistic in-memory recording works immediately in Chat B with zero DB writes.
    composer.update(visual_cx, |composer, cx| {
        composer.record_submitted_prompt(Some(&chat_b_id), "chat B fresh prompt", cx);
    });

    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "chat B fresh prompt"
    );

    // Returning to Chat A restores the real unsent draft (not "/review").
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_a_id, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "unsent draft"
    );
    assert_eq!(
        store.read_with(visual_cx, |s, _| {
            s.draft_for_chat(&chat_a_id).map(|d| d.text.clone())
        }),
        Some("unsent draft".to_string())
    );

    // 6. Editing a recalled history entry detaches from browsing mode so Down does not overwrite it.
    composer.update_in(visual_cx, |composer, window, cx| {
        window.focus(&composer.input_focus_handle(cx), cx);
    });

    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/review"
    );

    visual_cx.simulate_keystrokes("space");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/review "
    );

    visual_cx.simulate_keystrokes("down");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/review ",
        "editing a recalled entry must detach from history browsing"
    );
}

#[gpui::test]
async fn side_chat_up_down_recalls_prompt_history_and_restores_draft(cx: &mut TestAppContext) {
    init_test_app(cx);

    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open bridge");
    let ws_id = WorkspaceId::from("ws-side-history");
    let main_chat_id = ChatId::from("chat-side-history-main");
    let side_chat_id = ChatId::from("chat-side-history-side");

    // Seed workspace, main chat, and side chat transcript in SQLite before mounting MainView so
    // SideChatPane deterministically hydrates its history from SQLite on open.
    {
        let db = bridge.db_for_test();
        let root_path = temp_dir.path().to_string_lossy().to_string();
        let ws_id = ws_id.clone();
        let main_chat_id = main_chat_id.clone();
        let side_chat_id = side_chat_id.clone();

        db.write(move |db| {
            db.upsert_workspace(
                &WorkspaceConfig {
                    id: ws_id.clone(),
                    name: "SideHistoryWS".to_string(),
                    root_path: root_path.clone(),
                    additional_dirs: Vec::new(),
                    trust_policy: None,
                    default_provider_id: None,
                    workspace_type: WorkspaceType::Standard,
                    bot_id: None,
                    temporary: false,
                    pinned: false,
                    created_at_ms: 1_000,
                    updated_at_ms: 1_000,
                },
                None,
            )?;

            db.upsert_chat(&ChatRecord {
                chat_id: main_chat_id.clone(),
                workspace_id: ws_id.clone(),
                provider_id: None,
                provider_type: ProviderType::Claude,
                external_chat_id: ExternalChatId::from("ext-side-history-main"),
                cwd: root_path.clone(),
                title: "Main Chat".to_string(),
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
                backend_meta: Default::default(),
                created_at_ms: 1_000,
                updated_at_ms: 1_500,
                last_activity_at_ms: Some(1_500),
                archived_at_ms: None,
            })?;

            db.upsert_chat(&ChatRecord {
                chat_id: side_chat_id.clone(),
                workspace_id: ws_id,
                provider_id: None,
                provider_type: ProviderType::Claude,
                external_chat_id: ExternalChatId::from("ext-side-history-side"),
                cwd: root_path,
                title: "Side".to_string(),
                custom_title: None,
                lifecycle: ChatLifecycle::Open,
                hibernated: false,
                pinned: false,
                chat_type: ChatType::Side,
                parent_chat_id: Some(main_chat_id),
                forked_from_turn: None,
                forked_from_item_id: None,
                pending_handoff_text: None,
                tab_order: 0,
                last_mode_id: None,
                last_model_id: None,
                last_thought_level: None,
                usage: None,
                plan: Vec::new(),
                backend_meta: Default::default(),
                created_at_ms: 1_100,
                updated_at_ms: 2_000,
                last_activity_at_ms: Some(2_000),
                archived_at_ms: None,
            })?;

            db.append_transcript_items(
                &side_chat_id,
                0,
                &[
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("side-u1"),
                        turn: 1,
                        text: "side first".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1_000,
                    })),
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("side-u2"),
                        turn: 2,
                        text: "side second".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 2_000,
                    })),
                ],
            )
        })
        .await
        .expect("seed side chat history");
    }

    bridge
        .refresh_initial_hydration_for_test()
        .await
        .expect("refresh hydration");

    let (view, visual_cx) = mount_main_view(bridge, cx);
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    store.update(visual_cx, |store, cx| {
        store.select_chat(&main_chat_id, cx);
        store.set_right_panel_open(&main_chat_id, true, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.right_panel_state(&main_chat_id).hydrated)
        })
        .await,
        "right panel side chats must hydrate from SQLite"
    );

    store.update(visual_cx, |store, cx| {
        store.open_side_chat_tab(&main_chat_id, &side_chat_id, cx);
    });

    visual_cx.run_until_parked();

    let right_sidebar = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).right_sidebar().clone()
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            right_sidebar.read_with(vcx, |panel, cx| {
                panel.active_side_chat_history_len_for_test(cx) == 2
            })
        })
        .await,
        "SideChatPane prompt history should hydrate from SQLite transcript_items"
    );

    let side_input = right_sidebar.read_with(visual_cx, |panel, cx| {
        panel
            .active_side_chat_input_for_test(cx)
            .expect("active side chat input")
    });

    side_input.update_in(visual_cx, |input, window, cx| {
        input.set_text("side draft", window, cx);
        window.focus(&Focusable::focus_handle(input, cx), cx);
    });

    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();

    assert_eq!(
        side_input.read_with(visual_cx, |i, _| i.text().to_string()),
        "side second"
    );

    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();

    assert_eq!(
        side_input.read_with(visual_cx, |i, _| i.text().to_string()),
        "side first"
    );

    visual_cx.simulate_keystrokes("down");
    visual_cx.run_until_parked();

    assert_eq!(
        side_input.read_with(visual_cx, |i, _| i.text().to_string()),
        "side second"
    );

    visual_cx.simulate_keystrokes("down");
    visual_cx.run_until_parked();

    assert_eq!(
        side_input.read_with(visual_cx, |i, _| i.text().to_string()),
        "side draft"
    );
}

#[gpui::test]
async fn right_panel_wide_ratio_persistence_maximize_restore_left_inset_and_chat_width_sync(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");

    let bridge =
        AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open persistent test bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    // Resize the test window to a wide 1920px desktop viewport to verify removing 720px / 55% caps.
    visual_cx.simulate_resize(size(px(1920.0), px(900.0)));
    visual_cx.run_until_parked();

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let main_chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-right-panel-wide-test".to_string(),
                Some("WidePanel".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat = store
            .create_chat(Some(ws.id.clone()), None, Some("Wide Chat".to_string()), cx)
            .expect("main_chat");

        store.set_reduce_motion(true, cx);
        store.set_right_panel_open(&chat.chat_id, true, cx);

        chat
    });

    let _side = store
        .update(visual_cx, |s, cx| {
            s.create_side_chat(&main_chat.chat_id, Some("Wide Side".to_string()), cx)
        })
        .await
        .expect("create side chat");

    visual_cx.run_until_parked();

    let sidebar = view.read_with(visual_cx, |v, _| v.sidebar().clone());
    let sidebar_renders_before = sidebar.read_with(visual_cx, |s, _| s.render_count());

    // 1. Real pointer drag on the split handle widens the right panel past both old 720px and
    //    55% window caps, persists ratio bps without truncation, and causes zero SidebarView redraws.
    let initial_pane_bounds = visual_cx
        .debug_bounds("right-sidebar-pane")
        .expect("initial right-sidebar-pane bounds");

    let split_center = point(
        initial_pane_bounds.origin.x - px(INSET_MARGIN * 0.5),
        initial_pane_bounds.center().y,
    );

    let drag_target = point(split_center.x - px(520.0), split_center.y);

    visual_cx.simulate_mouse_move(split_center, None, Modifiers::none());
    visual_cx.simulate_mouse_down(split_center, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_target, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_target, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let right_pane_bounds = visual_cx
        .debug_bounds("right-sidebar-pane")
        .expect("right-sidebar-pane bounds after drag");

    let right_width_px = f32::from(right_pane_bounds.size.width);

    assert!(
        right_width_px > 1056.0,
        "dragging split handle on 1920px window must exceed old 55% (1056px) and 720px caps, got {right_width_px}"
    );
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        sidebar_renders_before,
        "dragging right panel must not redraw SidebarView"
    );

    bridge.flush_db().await;

    let reopened =
        AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("reopen persistent test bridge");

    let persisted_bps = reopened
        .hydrate_initial_state()
        .expect("hydrate after ratio commit")
        .persisted_app_state
        .desktop_ui
        .right_panel_width_bps
        .expect("persisted ratio bps");

    assert!(
        persisted_bps > 6500,
        "persisted ratio bps must reflect wide drag (>65%), got {persisted_bps}"
    );

    // Double-clicking the split handle resets back to the default ratio.
    let dragged_split_center = point(
        right_pane_bounds.origin.x - px(INSET_MARGIN * 0.5),
        right_pane_bounds.center().y,
    );

    visual_cx.simulate_mouse_move(dragged_split_center, None, Modifiers::none());

    visual_cx.simulate_event(MouseDownEvent {
        position: dragged_split_center,
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    });

    visual_cx.simulate_event(MouseUpEvent {
        position: dragged_split_center,
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 2,
    });

    visual_cx.run_until_parked();

    assert!(
        (store.read_with(visual_cx, |s, _| s
            .right_panel_sizing()
            .ratio()
            .expect("ratio after reset"))
            - RIGHT_PANEL_DEFAULT_RATIO)
            .abs()
            < 0.001,
        "double-clicking split handle must reset ratio to default"
    );

    // Commit a wide 75% ratio to exercise maximize/restore width restoration.
    store.update(visual_cx, |s, cx| {
        s.commit_right_panel_ratio(0.75, Some(1240.0), cx);
    });

    visual_cx.run_until_parked();

    let right_pane_bounds = visual_cx
        .debug_bounds("right-sidebar-pane")
        .expect("right-sidebar-pane bounds at 75%");

    let right_width_px = f32::from(right_pane_bounds.size.width);

    assert!(
        right_width_px > 1056.0,
        "75% ratio on 1920px window must exceed old caps, got {right_width_px}"
    );

    // 2. SideChatPane follows the global ChatWidthPreference setting and updates live.
    let side_chat_view = view
        .read_with(visual_cx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .right_sidebar()
                .read(cx)
                .active_side_chat_view_for_test(cx)
        })
        .expect("active side chat view");

    let initial_pref = store.read_with(visual_cx, |s, _| s.preferences().chat_width);

    assert_eq!(
        side_chat_view.read_with(visual_cx, |v, _| v.chat_width()),
        initial_pref
    );

    store.update(visual_cx, |s, cx| {
        s.set_chat_width(ChatWidthPreference::Full, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        side_chat_view.read_with(visual_cx, |v, _| v.chat_width()),
        ChatWidthPreference::Full
    );

    store.update(visual_cx, |s, cx| {
        s.set_chat_width(ChatWidthPreference::Comfortable, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        side_chat_view.read_with(visual_cx, |v, _| v.chat_width()),
        ChatWidthPreference::Comfortable
    );

    // 3. Clicking the top-right maximize button expands right sidebar across WorkspaceView,
    //    hides the main topbar header, and causes zero SidebarView redraws.
    let sidebar_renders_before_max = sidebar.read_with(visual_cx, |s, _| s.render_count());

    let max_btn_bounds = visual_cx
        .debug_bounds("right-sidebar-maximize-btn")
        .expect("maximize button bounds");

    visual_cx.simulate_click(max_btn_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        store.read_with(visual_cx, |s, _| s
            .is_right_panel_maximized(&main_chat.chat_id)),
        "clicking maximize button must maximize right panel"
    );
    assert!(
        visual_cx.debug_bounds("topbar-main-header").is_none(),
        "main topbar header must unmount while right panel is maximized"
    );
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        sidebar_renders_before_max,
        "maximizing right panel must not redraw SidebarView"
    );

    let maximized_bounds = visual_cx
        .debug_bounds("right-sidebar-pane")
        .expect("maximized right-sidebar-pane bounds");

    assert!(
        f32::from(maximized_bounds.size.width) > right_width_px + 250.0,
        "maximized right panel must expand over main column (before={right_width_px}, after={})",
        f32::from(maximized_bounds.size.width)
    );

    // 4. Collapsing the left sidebar while maximized must keep the tab strip clear of the
    //    floating top-left cluster (no overlap).
    store.update(visual_cx, |s, cx| s.toggle_sidebar(cx));
    visual_cx.run_until_parked();

    let left_cluster = visual_cx
        .debug_bounds("topbar-left-cluster")
        .expect("topbar-left-cluster bounds");

    let left_inset = visual_cx
        .debug_bounds("right-sidebar-left-inset")
        .expect("right-sidebar-left-inset bounds");

    assert!(
        f32::from(left_inset.right()) >= f32::from(left_cluster.right()),
        "maximized right-sidebar left inset ({}) must clear floating topbar-left-cluster ({})",
        f32::from(left_inset.right()),
        f32::from(left_cluster.right())
    );

    // Re-open left sidebar before testing restore.
    store.update(visual_cx, |s, cx| s.toggle_sidebar(cx));
    visual_cx.run_until_parked();

    // 5. Clicking the maximize/restore button again restores the prior 75% split and main column.
    let sidebar_renders_before_restore = sidebar.read_with(visual_cx, |s, _| s.render_count());

    let restore_btn_bounds = visual_cx
        .debug_bounds("right-sidebar-maximize-btn")
        .expect("restore button bounds");

    visual_cx.simulate_click(restore_btn_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        !store.read_with(visual_cx, |s, _| s
            .is_right_panel_maximized(&main_chat.chat_id)),
        "clicking restore button must unmaximize right panel"
    );
    assert!(
        visual_cx.debug_bounds("topbar-main-header").is_some(),
        "main topbar header must reappear after restore"
    );
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        sidebar_renders_before_restore,
        "restoring right panel must not redraw SidebarView"
    );

    let restored_bounds = visual_cx
        .debug_bounds("right-sidebar-pane")
        .expect("restored right-sidebar-pane bounds");

    assert!(
        (f32::from(restored_bounds.size.width) - right_width_px).abs() < 2.0,
        "restored width ({}) must match prior split width ({right_width_px})",
        f32::from(restored_bounds.size.width)
    );

    // 6. FocusOrQuoteComposer while maximized automatically restores the split so the main
    //    composer becomes visible again.
    store.update(visual_cx, |s, cx| {
        s.set_right_panel_maximized(&main_chat.chat_id, true, cx);
    });

    visual_cx.run_until_parked();

    assert!(store.read_with(visual_cx, |s, _| {
        s.is_right_panel_maximized(&main_chat.chat_id)
    }));

    view.update_in(visual_cx, |main_view, window, cx| {
        main_view.workspace_view().update(cx, |workspace, cx| {
            workspace.focus_or_quote_composer(window, cx);
        });
    });

    visual_cx.run_until_parked();

    assert!(
        !store.read_with(visual_cx, |s, _| s
            .is_right_panel_maximized(&main_chat.chat_id)),
        "focusing main composer while maximized must auto-restore right panel"
    );
    assert!(visual_cx.debug_bounds("topbar-main-header").is_some());

    // 7. Closing the right panel while maximized via topbar toggle resets maximized state.
    store.update(visual_cx, |s, cx| {
        s.set_right_panel_maximized(&main_chat.chat_id, true, cx);
    });

    visual_cx.run_until_parked();

    let toggle_bounds = visual_cx
        .debug_bounds("topbar-toggle-right-sidebar")
        .expect("topbar toggle button bounds");

    visual_cx.simulate_click(toggle_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(!store.read_with(visual_cx, |s, _| s.is_right_panel_open(&main_chat.chat_id)));
    assert!(!store.read_with(visual_cx, |s, _| {
        s.is_right_panel_maximized(&main_chat.chat_id)
    }));
}

#[gpui::test]
async fn right_sidebar_tab_strip_scrolls_horizontally_on_wheel_keeps_pill_width_and_reveals_active_tab(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let main_chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-right-tabs-scroll-test".to_string(),
                Some("TabsScroll".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat = store
            .create_chat(Some(ws.id.clone()), None, Some("Main Chat".to_string()), cx)
            .expect("main_chat");

        store.set_reduce_motion(true, cx);
        store.set_right_panel_open(&chat.chat_id, true, cx);

        chat
    });

    let mut side_ids = Vec::new();

    for idx in 1..=7 {
        let entry = store
            .update(visual_cx, |s, cx| {
                s.create_side_chat(&main_chat.chat_id, Some(format!("Side Tab {idx}")), cx)
            })
            .await
            .expect("create side tab");

        side_ids.push(entry.chat_id);
    }

    visual_cx.run_until_parked();

    let sidebar = view.read_with(visual_cx, |v, _| v.sidebar().clone());

    let tabs_handle = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .right_sidebar()
            .read(cx)
            .tabs_scroll_handle_for_test()
    });

    let tabs_viewport_bounds = visual_cx
        .debug_bounds("right-sidebar-tabs-scroll")
        .expect("right-sidebar-tabs-scroll bounds");

    let max_x = f32::from(tabs_handle.max_offset().x);

    assert!(
        max_x > 100.0,
        "7 side tabs must overflow horizontally instead of shrinking to fit, got max_offset.x = {max_x}"
    );

    // 1. Every tab pill retains minimum readable width (flex_shrink_0 + min_w).
    for id in &side_ids {
        let selector: &'static str =
            Box::leak(format!("right-sidebar-tab-{}", id.as_str()).into_boxed_str());

        if let Some(bounds) = visual_cx.debug_bounds(selector) {
            assert!(
                f32::from(bounds.size.width) >= 75.5,
                "tab pill must not shrink below min readable width, got {}",
                f32::from(bounds.size.width)
            );
        }
    }

    // 2. Newly created 7th tab is automatically scrolled into view at the far right.
    let offset_at_end = f32::from(tabs_handle.offset().x);

    assert!(
        offset_at_end < -50.0,
        "creating overflowing 7th tab must auto-scroll right, got offset.x = {offset_at_end}"
    );

    let last_selector: &'static str =
        Box::leak(format!("right-sidebar-tab-{}", side_ids[6].as_str()).into_boxed_str());

    let last_bounds = visual_cx
        .debug_bounds(last_selector)
        .expect("active 7th tab bounds");

    assert!(
        f32::from(last_bounds.right()) <= f32::from(tabs_viewport_bounds.right()) + 1.5,
        "active 7th tab right ({}) must be visible within viewport right ({})",
        f32::from(last_bounds.right()),
        f32::from(tabs_viewport_bounds.right())
    );

    assert!(
        visual_cx
            .debug_bounds("right-sidebar-tabs-fade-left")
            .is_some(),
        "left edge fade must show when scrolled right"
    );
    assert!(
        visual_cx
            .debug_bounds("right-sidebar-tabs-fade-right")
            .is_none(),
        "right edge fade must hide at the far right end"
    );

    // 3. Plain vertical mouse wheel (without Shift) scrolls the tab strip horizontally with
    //    zero SidebarView redraws.
    let sidebar_renders_before = sidebar.read_with(visual_cx, |s, _| s.render_count());

    visual_cx.simulate_event(ScrollEvent {
        position: tabs_viewport_bounds.center(),
        delta: ScrollDelta::Lines(point(0.0, 3.0)),
        modifiers: Modifiers::none(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

    let offset_after_wheel_up = f32::from(tabs_handle.offset().x);

    assert!(
        offset_after_wheel_up > offset_at_end + 40.0,
        "vertical wheel up without Shift must scroll tab strip left (before={offset_at_end}, after={offset_after_wheel_up})"
    );
    assert!(
        visual_cx
            .debug_bounds("right-sidebar-tabs-fade-right")
            .is_some(),
        "right edge fade must appear once scrolled away from the right edge"
    );

    visual_cx.simulate_event(ScrollEvent {
        position: tabs_viewport_bounds.center(),
        delta: ScrollDelta::Lines(point(0.0, -3.0)),
        modifiers: Modifiers::none(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

    let offset_after_wheel_down = f32::from(tabs_handle.offset().x);

    assert!(
        offset_after_wheel_down < offset_after_wheel_up - 40.0,
        "vertical wheel down without Shift must scroll tab strip right (before={offset_after_wheel_up}, after={offset_after_wheel_down})"
    );
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        sidebar_renders_before,
        "wheel-scrolling right sidebar tabs must not redraw SidebarView"
    );

    // 4. Native horizontal scroll (trackpad swipe / Shift+wheel) continues to work cleanly.
    visual_cx.simulate_event(ScrollEvent {
        position: tabs_viewport_bounds.center(),
        delta: ScrollDelta::Pixels(point(px(60.0), px(0.0))),
        modifiers: Modifiers::none(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

    let offset_after_native_hscroll = f32::from(tabs_handle.offset().x);

    assert!(
        offset_after_native_hscroll > offset_after_wheel_down + 20.0,
        "native horizontal scroll must still move tab strip (before={offset_after_wheel_down}, after={offset_after_native_hscroll})"
    );

    // 5. Selecting the off-screen first tab auto-scrolls it back into view, and reopening a
    //    hidden tab from history auto-scrolls it into view too.
    store.update(visual_cx, |s, cx| {
        s.select_right_panel_tab(
            &main_chat.chat_id,
            AuxTabId::SideChat(side_ids[0].clone()),
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        f32::from(tabs_handle.offset().x).abs() < 1.5,
        "selecting first tab must scroll back to left edge, got offset.x = {}",
        f32::from(tabs_handle.offset().x)
    );
    assert!(
        visual_cx
            .debug_bounds("right-sidebar-tabs-fade-left")
            .is_none(),
        "left edge fade must hide at left edge"
    );
    assert!(
        visual_cx
            .debug_bounds("right-sidebar-tabs-fade-right")
            .is_some(),
        "right edge fade must show at left edge when overflowing"
    );

    store.update(visual_cx, |s, cx| {
        s.close_right_panel_tab(
            &main_chat.chat_id,
            &AuxTabId::SideChat(side_ids[6].clone()),
            cx,
        );

        s.open_side_chat_tab(&main_chat.chat_id, &side_ids[6], cx);
    });

    visual_cx.run_until_parked();

    assert!(
        f32::from(tabs_handle.offset().x) < -50.0,
        "reopening a hidden tab at the end must auto-scroll it into view, got offset.x = {}",
        f32::from(tabs_handle.offset().x)
    );
}

#[gpui::test]
async fn async_and_optional_question_cards_lifecycle_and_focus(cx: &mut TestAppContext) {
    init_test_app(cx);

    use nmd_chat::agent_client::{
        AgentClient, BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent,
        InitializeOutcome, ListedExternalChat, PromptOutcome, PromptStopReason, PromptSubmission,
        QuestionDecision, SteerOutcome,
    };
    use nmd_protocol::chat::{
        QuestionField, QuestionFieldType, QuestionOption, QuestionPrompt,
        QuestionPromptDeliveryMode, QuestionPromptSource, SteeringMode,
    };
    use tokio::sync::Notify;
    use tokio::sync::mpsc::UnboundedSender;

    struct MockAsyncAndOptionalClient {
        events_tx: UnboundedSender<ClientEvent>,
        steered_texts: Arc<Mutex<Vec<String>>>,
        steer_notify: Arc<Notify>,
        optional_decision: Arc<Mutex<Option<QuestionDecision>>>,
    }

    impl AgentClient for MockAsyncAndOptionalClient {
        fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
            Box::pin(async {
                Ok(InitializeOutcome {
                    agent_name: Some("MockCodex".to_string()),
                    agent_version: None,
                    capabilities: ClientCapabilities {
                        steering_mode: Some(SteeringMode::Extension),
                        ..ClientCapabilities::default()
                    },
                })
            })
        }

        fn start_chat(
            &self,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            Box::pin(async {
                Ok(ChatSessionStart {
                    external_chat_id: ExternalChatId::from("ext-async-ui-1"),
                    config_options: Vec::new(),
                    commands: Vec::new(),
                })
            })
        }

        fn load_chat(
            &self,
            external_chat_id: ExternalChatId,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            Box::pin(async move {
                Ok(ChatSessionStart {
                    external_chat_id,
                    config_options: Vec::new(),
                    commands: Vec::new(),
                })
            })
        }

        fn resume_chat(
            &self,
            external_chat_id: ExternalChatId,
            cwd: String,
            additional_dirs: Vec<String>,
            mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            self.load_chat(external_chat_id, cwd, additional_dirs, mcp_servers)
        }

        fn fork_chat(
            &self,
            source_external_chat_id: ExternalChatId,
            cwd: String,
            additional_dirs: Vec<String>,
            mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            self.load_chat(source_external_chat_id, cwd, additional_dirs, mcp_servers)
        }

        fn list_chats(
            &self,
            _cwd: Option<String>,
        ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, ChatError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let tx = self.events_tx.clone();
            let steer_notify = Arc::clone(&self.steer_notify);
            let optional_decision = Arc::clone(&self.optional_decision);

            Box::pin(async move {
                let async_prompt = QuestionPrompt {
                    question_request_id: nmd_chat_core::async_question_request_id("async-ui-1"),
                    source: QuestionPromptSource::AsyncMessage,
                    delivery_mode: QuestionPromptDeliveryMode::Async,
                    source_message_id: Some("async-ui-1".to_string()),
                    tool_call_id: None,
                    message: None,
                    questions: vec![QuestionField {
                        id: "q_0".to_string(),
                        header: None,
                        prompt: "Which target cluster?".to_string(),
                        input_type: QuestionFieldType::SingleSelect,
                        options: vec![
                            QuestionOption {
                                id: "Staging".to_string(),
                                label: "Staging".to_string(),
                                description: None,
                                recommended: None,
                            },
                            QuestionOption {
                                id: "Prod".to_string(),
                                label: "Prod".to_string(),
                                description: None,
                                recommended: None,
                            },
                        ],
                        required: true,
                        allow_other: true,
                        other_field_id: None,
                        other_placeholder: None,
                        default_value: None,
                        min_length: None,
                        min_items: None,
                        max_items: None,
                    }],
                    subagent_id: None,
                    subagent_label: None,
                };

                let _ = tx.send(ClientEvent::AsyncQuestionMessage {
                    message_id: "async-ui-1".to_string(),
                    text: "Which target cluster?\n- Staging\n- Prod".to_string(),
                    prompt: async_prompt,
                });

                // Wait until the user answers the async question via steer_turn.
                steer_notify.notified().await;

                // Then issue an optional (`isBlocking: false`) question prompt.
                let (opt_tx, opt_rx) = oneshot::channel();

                let _ = tx.send(ClientEvent::QuestionRequested {
                    prompt: QuestionPrompt {
                        question_request_id: "opt-ui-1".to_string(),
                        source: QuestionPromptSource::ElicitationForm,
                        delivery_mode: QuestionPromptDeliveryMode::Optional,
                        source_message_id: None,
                        tool_call_id: None,
                        message: None,
                        questions: vec![QuestionField {
                            id: "fmt".to_string(),
                            header: Some("Format".to_string()),
                            prompt: "Run formatter?".to_string(),
                            input_type: QuestionFieldType::SingleSelect,
                            options: vec![QuestionOption {
                                id: "Yes".to_string(),
                                label: "Yes".to_string(),
                                description: None,
                                recommended: None,
                            }],
                            required: true,
                            allow_other: true,
                            other_field_id: None,
                            other_placeholder: None,
                            default_value: None,
                            min_length: None,
                            min_items: None,
                            max_items: None,
                        }],
                        subagent_id: None,
                        subagent_label: None,
                    },
                    responder: opt_tx,
                });

                *optional_decision.lock() =
                    Some(opt_rx.await.unwrap_or(QuestionDecision::Cancelled));

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn steer_turn(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<SteerOutcome, ChatError>> {
            let steered_texts = Arc::clone(&self.steered_texts);
            let steer_notify = Arc::clone(&self.steer_notify);

            Box::pin(async move {
                steered_texts.lock().push(submission.text);
                steer_notify.notify_one();

                Ok(SteerOutcome::Steered)
            })
        }

        fn cancel_turn(
            &self,
            _external_chat_id: ExternalChatId,
        ) -> BoxFuture<'_, Result<(), ChatError>> {
            Box::pin(async { Ok(()) })
        }

        fn set_mode(
            &self,
            _external_chat_id: ExternalChatId,
            _mode_id: String,
        ) -> BoxFuture<'_, Result<(), ChatError>> {
            Box::pin(async { Ok(()) })
        }

        fn set_config_option(
            &self,
            _external_chat_id: ExternalChatId,
            _config_id: String,
            _value: String,
        ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    let dir = TempDir::new().expect("temp dir");
    let steered_texts = Arc::new(Mutex::new(Vec::<String>::new()));
    let steer_notify = Arc::new(Notify::new());
    let optional_decision = Arc::new(Mutex::new(None::<QuestionDecision>));

    let steered_for_factory = Arc::clone(&steered_texts);
    let notify_for_factory = Arc::clone(&steer_notify);
    let opt_for_factory = Arc::clone(&optional_decision);

    let bridge = AppRuntime::open_in_memory_with_factory(
        dir.path(),
        Some(simple_client_factory(move |events_tx| {
            MockAsyncAndOptionalClient {
                events_tx,
                steered_texts: Arc::clone(&steered_for_factory),
                steer_notify: Arc::clone(&notify_for_factory),
                optional_decision: Arc::clone(&opt_for_factory),
            }
        })),
    )
    .expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    wait_for_runtime(&bridge, visual_cx).await;

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("AsyncQ".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, Some("Async UI".to_string()), cx)
            .expect("create chat");
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        let handle = composer.input_focus_handle(cx);

        window.focus(&handle, cx);
        composer.set_draft_text("Start async question flow", window, cx);
        composer.submit_current(window, cx);
        window.focus(&handle, cx);
    });

    // 1. Async question card arrives expanded by default with Async badge + "Answer later" button.
    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("question-prompt-card").is_some()
            && visual_cx.debug_bounds("question-async-badge").is_some()
            && visual_cx
                .debug_bounds("question-answer-later-btn")
                .is_some()
    })
    .await;

    let composer_still_focused =
        visual_cx.update(|window, cx| composer.read(cx).input_focus_handle(cx).is_focused(window));

    assert!(
        composer_still_focused,
        "async question arrival must expand without stealing focus from composer input"
    );

    // 2. Click "Answer later" -> floating card hides while transcript keeps the reopen button.
    click_debug_no_park(visual_cx, "question-answer-later-btn");

    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("question-prompt-card").is_none()
            && visual_cx
                .debug_bounds("reopen-async-question-btn:async-ui-1")
                .is_some()
    })
    .await;

    // 3. Click "Answer questions" on the transcript message -> card reopens!
    click_debug_no_park(visual_cx, "reopen-async-question-btn:async-ui-1");

    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("question-prompt-card").is_some()
    })
    .await;

    // 4. Select Staging & submit -> triggers steer_turn with reply block and hides reopen button.
    click_debug(visual_cx, "question-opt:q_0:Staging");
    click_debug_no_park(visual_cx, "question-submit-btn");

    // 5. Optional (`isBlocking: false`) question arrives next -> shows Optional badge & Skip button.
    wait_until(visual_cx, 100, 15, |visual_cx| {
        visual_cx.debug_bounds("question-optional-badge").is_some()
            && visual_cx
                .debug_bounds("question-skip-optional-btn")
                .is_some()
    })
    .await;

    {
        let steered = steered_texts.lock();

        assert_eq!(steered.len(), 1);

        let parsed = nmd_chat_core::parse_async_question_reply_message(&steered[0])
            .expect("steered async reply block");

        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].answer, "Staging");
    }

    assert!(
        visual_cx
            .debug_bounds("reopen-async-question-btn:async-ui-1")
            .is_none(),
        "reopen button must disappear once async question is answered"
    );

    // 6. Click Skip on Optional question -> delivers QuestionDecision::Declined.
    click_debug_no_park(visual_cx, "question-skip-optional-btn");

    wait_until(visual_cx, 100, 15, |_visual_cx| {
        optional_decision.lock().is_some()
    })
    .await;

    assert_eq!(*optional_decision.lock(), Some(QuestionDecision::Declined));
}

#[gpui::test]
async fn delete_workspace_dialog_offers_three_horizontal_actions_and_keep_data_restores_on_readd(
    cx: &mut TestAppContext,
) {
    use nmd_protocol::chat::StoredComposerDraft;

    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (store, overlays) =
        view.read_with(visual_cx, |v, _| (v.state().clone(), v.overlays().clone()));

    let ws_path = temp_dir
        .path()
        .join("keep-data-ws")
        .to_string_lossy()
        .into_owned();

    let (ws, chat, term) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(ws_path.clone(), Some("Keep Data WS".to_string()), cx)
            .expect("add workspace");

        let chat = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Preserved Task".to_string()),
                cx,
            )
            .expect("create chat");

        store.ensure_chat_persisted(&chat.chat_id);

        store.save_chat_draft(
            &chat.chat_id,
            StoredComposerDraft {
                text: "keep this draft".to_string(),
                ..StoredComposerDraft::default()
            },
        );

        let term = store
            .create_terminal_tab(Some(ws.id.clone()), None, None, cx)
            .expect("create workspace terminal");

        (ws, chat, term)
    });

    visual_cx.run_until_parked();

    // 1. Open delete workspace dialog and verify all three action buttons align horizontally.
    overlays.update(visual_cx, |o, cx| {
        o.confirm_delete_workspace(ws.id.clone(), ws.name.clone(), cx);
    });

    visual_cx.run_until_parked();

    let with_data_bounds = visual_cx
        .debug_bounds("confirm-ok:confirm-delete-workspace")
        .expect("Delete this workspace and its data button must render");

    let keep_data_bounds = visual_cx
        .debug_bounds("confirm-keep-data:confirm-delete-workspace")
        .expect("Delete this workspace button must render");

    let cancel_bounds = visual_cx
        .debug_bounds("confirm-cancel:confirm-delete-workspace")
        .expect("Cancel button must render");

    assert!(
        (f32::from(with_data_bounds.center().y) - f32::from(keep_data_bounds.center().y)).abs()
            <= 2.0
            && (f32::from(keep_data_bounds.center().y) - f32::from(cancel_bounds.center().y)).abs()
                <= 2.0,
        "three workspace delete actions must be laid out horizontally: with_data={with_data_bounds:?}, keep_data={keep_data_bounds:?}, cancel={cancel_bounds:?}"
    );

    let mut xs = [with_data_bounds, keep_data_bounds, cancel_bounds];

    xs.sort_by(|a, b| f32::from(a.origin.x).total_cmp(&f32::from(b.origin.x)));

    assert!(
        xs[0].right() <= xs[1].left() && xs[1].right() <= xs[2].left(),
        "horizontal delete dialog buttons must not overlap: {xs:?}"
    );

    // 2. Clicking Cancel keeps the workspace and its chat intact.
    click_debug(visual_cx, "confirm-cancel:confirm-delete-workspace");

    store.read_with(visual_cx, |s, _| {
        assert_eq!(s.workspaces().len(), 1);
        assert_eq!(s.chats().len(), 1);
    });

    // 3. Clicking "Delete this workspace" removes it from active views while preserving DB rows.
    overlays.update(visual_cx, |o, cx| {
        o.confirm_delete_workspace(ws.id.clone(), ws.name.clone(), cx);
    });

    visual_cx.run_until_parked();

    click_debug(visual_cx, "confirm-keep-data:confirm-delete-workspace");

    store.read_with(visual_cx, |s, _| {
        assert!(s.workspaces().is_empty());
        assert!(s.chats().is_empty());
        assert!(s.terminals().is_empty());
        assert!(s.draft_for_chat(&chat.chat_id).is_none());
    });

    let hydrated_removed = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate after keep-data remove");

    assert!(hydrated_removed.workspaces.is_empty());
    assert_eq!(hydrated_removed.removed_workspaces.len(), 1);
    assert_eq!(hydrated_removed.removed_workspaces[0].id, ws.id);
    assert!(hydrated_removed.chats.is_empty());
    assert!(hydrated_removed.terminals.is_empty());

    // 4. Re-adding the same folder restores the original workspace ID and rehydrates saved data.
    let restored_ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(ws_path.clone(), None, cx)
            .expect("re-add previously removed workspace")
    });

    assert_eq!(
        restored_ws.id, ws.id,
        "re-adding a keep-data removed workspace must reuse its original ID"
    );

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.chats().iter().any(|c| c.chat_id == chat.chat_id)
                    && s.terminals().iter().any(|t| t.id == term.id)
                    && s.draft_for_chat(&chat.chat_id)
                        .is_some_and(|d| d.text == "keep this draft")
            })
        })
        .await,
        "re-adding workspace must restore preserved chats, terminals, and drafts"
    );

    // 5. Clicking "Delete this workspace and its data" permanently purges SQLite rows.
    overlays.update(visual_cx, |o, cx| {
        o.confirm_delete_workspace(ws.id.clone(), ws.name.clone(), cx);
    });

    visual_cx.run_until_parked();

    click_debug(visual_cx, "confirm-ok:confirm-delete-workspace");

    let hydrated_deleted = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate after delete with data");

    assert!(hydrated_deleted.workspaces.is_empty());
    assert!(hydrated_deleted.removed_workspaces.is_empty());
    assert!(hydrated_deleted.chats.is_empty());

    let fresh_ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(ws_path, None, cx)
            .expect("add workspace after full delete")
    });

    assert_ne!(
        fresh_ws.id, ws.id,
        "re-adding after deleting with data must create a brand-new workspace ID"
    );
}

#[gpui::test]
async fn settings_chat_recap_panel_loads_metrics_across_day_week_and_month(
    cx: &mut TestAppContext,
) {
    use nmd_base::id::ToolCallId;
    use nmd_protocol::chat::{
        AssistantMessageItem, ThoughtItem, ToolCallItem, ToolCallStatus, ToolCallType,
        TranscriptItem, UserMessageItem,
    };
    use nmd_protocol::chat_recap::RecapGranularity;

    let temp_dir = TempDir::new().expect("temp data dir");
    let ws_dir = TempDir::new().expect("workspace dir");
    let ws_path = ws_dir.path().to_string_lossy().to_string();
    let now = now_ms();

    {
        let ws_path_seed = ws_path.clone();

        let (db, ()) = Database::open_and_hydrate(temp_dir.path().join("nmd.sqlite"), move |db| {
            let ws = WorkspaceConfig {
                id: WorkspaceId::from("ws-recap"),
                name: "RecapRepo".to_string(),
                root_path: ws_path_seed.clone(),
                additional_dirs: Vec::new(),
                trust_policy: None,
                default_provider_id: None,
                workspace_type: WorkspaceType::Standard,
                bot_id: None,
                temporary: false,
                pinned: false,
                created_at_ms: now,
                updated_at_ms: now,
            };

            db.upsert_workspace(&ws, None)?;

            let chat_a = ChatRecord {
                chat_id: ChatId::from("chat-recap-a"),
                workspace_id: ws.id.clone(),
                provider_id: None,
                provider_type: ProviderType::Claude,
                external_chat_id: ExternalChatId::from("ext-recap-a"),
                cwd: ws_path_seed.clone(),
                title: "Implement Chat Recap".to_string(),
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
                last_model_id: Some("claude-sonnet-4-5".to_string()),
                last_thought_level: None,
                usage: None,
                plan: Vec::new(),
                backend_meta: ChatBackendMeta::default(),
                created_at_ms: now,
                updated_at_ms: now,
                last_activity_at_ms: Some(now),
                archived_at_ms: None,
            };

            let chat_b = ChatRecord {
                chat_id: ChatId::from("chat-recap-b"),
                workspace_id: ws.id.clone(),
                provider_id: None,
                provider_type: ProviderType::Codex,
                external_chat_id: ExternalChatId::from("ext-recap-b"),
                cwd: ws_path_seed,
                title: "Verify storage tests".to_string(),
                custom_title: None,
                lifecycle: ChatLifecycle::Closed,
                hibernated: false,
                pinned: false,
                chat_type: ChatType::Main,
                parent_chat_id: None,
                forked_from_turn: None,
                forked_from_item_id: None,
                pending_handoff_text: None,
                tab_order: 1,
                last_mode_id: None,
                last_model_id: Some("gpt-5.3-codex".to_string()),
                last_thought_level: None,
                usage: None,
                plan: Vec::new(),
                backend_meta: ChatBackendMeta::default(),
                created_at_ms: now,
                updated_at_ms: now,
                last_activity_at_ms: Some(now),
                archived_at_ms: None,
            };

            db.upsert_chat(&chat_a)?;
            db.upsert_chat(&chat_b)?;

            db.append_transcript_items(
                &chat_a.chat_id,
                0,
                &[
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("u-a1"),
                        turn: 1,
                        text: "你好世界".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: now,
                    })),
                    TranscriptItem::Thought(Box::new(ThoughtItem {
                        id: TranscriptItemId::from("th-a1"),
                        turn: 1,
                        text: "思考文本不计入输出".to_string(),
                        streaming: false,
                        created_at_ms: now,
                    })),
                    TranscriptItem::ToolCall(Box::new(ToolCallItem {
                        id: TranscriptItemId::from("tc-a1"),
                        turn: 1,
                        tool_call_id: ToolCallId::from("call-a1"),
                        name: "edit_file".to_string(),
                        title: "Edit file".to_string(),
                        tool_type: ToolCallType::Edit,
                        status: ToolCallStatus::Completed,
                        locations: Vec::new(),
                        diffs: None,
                        images: None,
                        html_render: None,
                        input_text: None,
                        output_text: None,
                        exit_code: None,
                        created_at_ms: now,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("a-a1"),
                        turn: 1,
                        text: "已完成实现".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: false,
                        created_at_ms: now,
                    })),
                ],
            )?;

            db.append_transcript_items(
                &chat_b.chat_id,
                0,
                &[
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("u-b1"),
                        turn: 1,
                        text: "check".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: now,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("a-b1"),
                        turn: 1,
                        text: "passed!".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: false,
                        created_at_ms: now,
                    })),
                ],
            )?;

            Ok(())
        })
        .expect("open sqlite");

        drop(db);
    }

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (overlays, settings_dialog) = view.read_with(visual_cx, |v, _| {
        (v.overlays.clone(), v.settings_dialog.clone())
    });

    overlays.update(visual_cx, |o, cx| {
        o.open_settings(cx);
    });

    visual_cx.run_until_parked();

    settings_dialog.update(visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::ChatRecap, cx);
    });

    let panel =
        settings_dialog.read_with(visual_cx, |dlg, _| dlg.chat_recap_panel_for_test().clone());

    assert!(
        pump_until(visual_cx, |vcx| {
            panel.read_with(vcx, |p, _| p.snapshot_for_test().is_some())
        })
        .await,
        "ChatRecapSettingsPanel should load snapshot asynchronously"
    );

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("settings-chat-recap-section")
            .is_some()
    );
    assert!(visual_cx.debug_bounds("chat-recap-kpi:prompts").is_some());
    assert!(visual_cx.debug_bounds("chat-recap-kpi:tools").is_some());
    assert!(visual_cx.debug_bounds("chat-recap-kpi:sessions").is_some());
    assert!(
        visual_cx
            .debug_bounds("chat-recap-kpi:top-harness")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("chat-recap-kpi:input-chars")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("chat-recap-kpi:output-chars")
            .is_some()
    );

    panel.read_with(visual_cx, |p, _| {
        let snap = p.snapshot_for_test().expect("loaded week snapshot");

        assert_eq!(snap.granularity, RecapGranularity::Week);
        assert_eq!(snap.buckets.len(), 7);
        assert_eq!(snap.summary.prompt_count, 2);
        assert_eq!(snap.summary.tool_call_count, 1);
        assert_eq!(snap.summary.active_session_count, 2);
        assert_eq!(snap.summary.input_chars, 9); // "你好世界" (4) + "check" (5)
        assert_eq!(snap.summary.output_chars, 12); // "已完成实现" (5) + "passed!" (7)
        assert_eq!(snap.summary.thought_chars, 9);
    });

    // Switch to Day (24 hourly buckets) and Month (28..31 daily buckets).
    panel.update(visual_cx, |p, cx| {
        p.set_granularity_for_test(RecapGranularity::Day, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            panel.read_with(vcx, |p, _| {
                p.snapshot_for_test()
                    .is_some_and(|s| s.granularity == RecapGranularity::Day)
            })
        })
        .await
    );

    panel.read_with(visual_cx, |p, _| {
        assert_eq!(p.snapshot_for_test().unwrap().buckets.len(), 24);
    });

    panel.update(visual_cx, |p, cx| {
        p.set_granularity_for_test(RecapGranularity::Month, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            panel.read_with(vcx, |p, _| {
                p.snapshot_for_test()
                    .is_some_and(|s| s.granularity == RecapGranularity::Month)
            })
        })
        .await
    );

    panel.read_with(visual_cx, |p, _| {
        let len = p.snapshot_for_test().unwrap().buckets.len();

        assert!((28..=31).contains(&len));
    });
}
