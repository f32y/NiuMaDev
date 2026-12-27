//! Single-owner UI-thread lifecycle manager for lazy inline HTML WebViews.
//!
//! Guarantees:
//! 1. **Zero startup load**: the underlying platform WebView runtime is not prepared or created
//!    until the user clicks Preview on an HTML frame.
//! 2. **Bounded concurrency**: at most `MAX_ACTIVE_HTML_WEBVIEWS` live WebView instances stay
//!    mounted at once; opening another evicts the least-recently-used preview cleanly.
//! 3. **Immediate tab teardown + global idle grace period**: closing/hibernating/evicting a tab
//!    immediately destroys that tab's WebView instances; once active previews across all tabs drop
//!    to zero, a single grace timer (default 60s) fires to shut down the WebView runtime/process.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fs, mem, process};

use futures::StreamExt as _;
use futures::channel::{mpsc, oneshot};
use gpui::{
    AnyWindowHandle, App, AppContext, BackgroundExecutor, BorrowAppContext, EntityId, Global, Hsla,
    NativeView, Rgba, SharedString, Task, WeakEntity, Window,
};
use nmd_base::id::{ChatId, HtmlRenderId};
use nmd_base::time::now_ms;
use nmd_html_render::{
    HtmlBridgeImageItem, HtmlBridgeMessage, HtmlRenderAppearance, HtmlRenderHeightDecision,
    HtmlRenderHeightGovernor, HtmlRenderTheme, html_render_theme_fragment,
    html_render_theme_update_script, html_render_url, inject_html_render_bootstrap,
    parse_html_bridge_message,
};
use nmd_protocol::chat::{
    HTML_RENDER_DEFAULT_HEIGHT, HTML_RENDER_MAX_HEIGHT, HtmlRenderRef, clamp_html_render_height,
};
use nmd_ui::{ActiveTheme, Theme};
use rustc_hash::FxHashMap;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::cache_util::{
    BoundedLru, FNV_OFFSET_BASIS, composite_rgba, fnv_mix, opaque_base, rgba_hex,
};
use crate::chat_view::{ChatView, ChatViewEvent};
use crate::html_frame::backend::{
    HtmlDocumentRegistry, PendingCreate, PlatformPendingWebViewInstance, PlatformWebViewBackend,
    PlatformWebViewInstance, PlatformWebViewRuntime, WEBVIEW2_TEMP_DIR_PREFIX, WebViewCreateError,
    WebViewCreateParams,
};
#[cfg(target_os = "macos")]
use crate::html_frame::macos::MacWebViewBackend;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
use crate::html_frame::unsupported::UnsupportedWebViewBackend;
#[cfg(target_os = "windows")]
use crate::html_frame::windows::WindowsWebViewBackend;
use crate::image_cache::{ImageGalleryItem, ImageLightboxRequest, ImageSourceRef};

/// Default idle grace window after the last active HTML preview closes before tearing down the
/// shared WebView engine/process.
pub const DEFAULT_HTML_WEBVIEW_IDLE_GRACE: Duration = Duration::from_secs(60);

/// Maximum number of concurrently live inline HTML WebView instances across all tabs.
pub const MAX_ACTIVE_HTML_WEBVIEWS: usize = 6;

const MAX_CACHED_HTML_HEIGHTS: usize = 64;
const MAX_MARKDOWN_HTML_BYTES: usize = 512 * 1024;
const LINK_OPEN_COOLDOWN: Duration = Duration::from_secs(2);

const LIGHT_CHART_PALETTE: [&str; 5] = ["#0d9488", "#d97706", "#9333ea", "#e11d48", "#65a30d"];
const DARK_CHART_PALETTE: [&str; 5] = ["#2dd4bf", "#fbbf24", "#c084fc", "#fb7185", "#a3e635"];

const DEFAULT_SANS_FALLBACK: &str = r#"-apple-system, BlinkMacSystemFont, "Segoe UI", "Inter", "PingFang SC", "Microsoft YaHei UI", "Microsoft YaHei", system-ui, sans-serif"#;

const DEFAULT_MONO_FALLBACK: &str =
    r#""SF Mono", "SFMono-Regular", Menlo, Consolas, "Liberation Mono", monospace"#;

#[cfg(target_os = "macos")]
pub(crate) type ActiveWebViewBackend = MacWebViewBackend;

#[cfg(target_os = "windows")]
pub(crate) type ActiveWebViewBackend = WindowsWebViewBackend;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(crate) type ActiveWebViewBackend = UnsupportedWebViewBackend;

type GlobalWebViewBackend = SwitchableWebViewBackend;

struct HtmlWebViewUseMockBackend(bool);

impl Global for HtmlWebViewUseMockBackend {}

/// Switches the global HTML WebView manager in this `App` context to a lightweight in-memory mock
/// backend so GPUI integration tests can exercise manual preview clicks and tab teardown off the
/// macOS main thread without loading WebKit.
#[doc(hidden)]
pub fn configure_html_webview_mock_backend(cx: &mut App) {
    cx.set_global(HtmlWebViewUseMockBackend(true));
}

struct TestMockWebViewInstance;

struct TestMockPendingInstance(TestMockWebViewInstance);

struct TestMockWebViewRuntime;

impl PlatformWebViewInstance for TestMockWebViewInstance {
    fn native_view(&self) -> Option<NativeView> {
        None
    }

    fn set_background(&self, _color: Hsla, _cx: &mut App) {}

    fn set_allow_internal_scroll(&self, _allow: bool) {}

    fn eval_script(&self, _script: &str) {}

    fn reload(&self, _url: &str) {}

    fn destroy(&mut self) {}
}

impl PlatformPendingWebViewInstance for TestMockPendingInstance {
    type Instance = TestMockWebViewInstance;

    fn attach(
        self,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Result<Self::Instance, WebViewCreateError> {
        Ok(self.0)
    }

    fn cancel(self) {}
}

impl PlatformWebViewRuntime for TestMockWebViewRuntime {
    type Instance = TestMockWebViewInstance;

    type Pending = TestMockPendingInstance;

    fn begin_create_instance(
        &mut self,
        _params: WebViewCreateParams,
        _window: &mut Window,
        _cx: &mut App,
    ) -> PendingCreate<Self::Pending> {
        PendingCreate::Ready(Ok(TestMockPendingInstance(TestMockWebViewInstance)))
    }

    fn shutdown(&mut self) {}
}

enum SwitchableWebViewInstance {
    Platform(
        <<ActiveWebViewBackend as PlatformWebViewBackend>::Runtime as PlatformWebViewRuntime>::Instance,
    ),
    Mock(TestMockWebViewInstance),
}

impl PlatformWebViewInstance for SwitchableWebViewInstance {
    fn native_view(&self) -> Option<NativeView> {
        match self {
            Self::Platform(inst) => inst.native_view(),
            Self::Mock(inst) => inst.native_view(),
        }
    }

    fn set_background(&self, color: Hsla, cx: &mut App) {
        match self {
            Self::Platform(inst) => inst.set_background(color, cx),
            Self::Mock(inst) => inst.set_background(color, cx),
        }
    }

    fn set_allow_internal_scroll(&self, allow: bool) {
        match self {
            Self::Platform(inst) => inst.set_allow_internal_scroll(allow),
            Self::Mock(inst) => inst.set_allow_internal_scroll(allow),
        }
    }

    fn eval_script(&self, script: &str) {
        match self {
            Self::Platform(inst) => inst.eval_script(script),
            Self::Mock(inst) => inst.eval_script(script),
        }
    }

    fn reload(&self, url: &str) {
        match self {
            Self::Platform(inst) => inst.reload(url),
            Self::Mock(inst) => inst.reload(url),
        }
    }

    fn destroy(&mut self) {
        match self {
            Self::Platform(inst) => inst.destroy(),
            Self::Mock(inst) => inst.destroy(),
        }
    }
}

enum SwitchablePendingInstance {
    Platform(
        <<ActiveWebViewBackend as PlatformWebViewBackend>::Runtime as PlatformWebViewRuntime>::Pending,
    ),
    Mock(TestMockPendingInstance),
}

impl PlatformPendingWebViewInstance for SwitchablePendingInstance {
    type Instance = SwitchableWebViewInstance;

    fn attach(
        self,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Self::Instance, WebViewCreateError> {
        match self {
            Self::Platform(pending) => pending
                .attach(window, cx)
                .map(SwitchableWebViewInstance::Platform),
            Self::Mock(pending) => pending
                .attach(window, cx)
                .map(SwitchableWebViewInstance::Mock),
        }
    }

    fn cancel(self) {
        match self {
            Self::Platform(pending) => pending.cancel(),
            Self::Mock(pending) => pending.cancel(),
        }
    }
}

enum SwitchableWebViewRuntime {
    Platform(<ActiveWebViewBackend as PlatformWebViewBackend>::Runtime),
    Mock(TestMockWebViewRuntime),
}

impl PlatformWebViewRuntime for SwitchableWebViewRuntime {
    type Instance = SwitchableWebViewInstance;

    type Pending = SwitchablePendingInstance;

    fn begin_create_instance(
        &mut self,
        params: WebViewCreateParams,
        window: &mut Window,
        cx: &mut App,
    ) -> PendingCreate<Self::Pending> {
        match self {
            Self::Platform(runtime) => runtime
                .begin_create_instance(params, window, cx)
                .map(SwitchablePendingInstance::Platform),
            Self::Mock(runtime) => runtime
                .begin_create_instance(params, window, cx)
                .map(SwitchablePendingInstance::Mock),
        }
    }

    fn shutdown(&mut self) {
        match self {
            Self::Platform(runtime) => runtime.shutdown(),
            Self::Mock(runtime) => runtime.shutdown(),
        }
    }
}

struct SwitchableWebViewBackend;

impl PlatformWebViewBackend for SwitchableWebViewBackend {
    type Runtime = SwitchableWebViewRuntime;

    fn prepare_off_thread(temp_dir: Option<&Path>) -> Result<(), WebViewCreateError> {
        ActiveWebViewBackend::prepare_off_thread(temp_dir)
    }

    fn init_runtime(
        background_executor: BackgroundExecutor,
        temp_dir: Option<PathBuf>,
    ) -> PendingCreate<Self::Runtime> {
        ActiveWebViewBackend::init_runtime(background_executor, temp_dir)
            .map(SwitchableWebViewRuntime::Platform)
    }
}

/// Blocking disk loader injected by `AppRuntime` (invoked exclusively on GPUI's background
/// executor, never on the UI thread).
pub type HtmlDocumentLoader = Arc<dyn Fn(&HtmlRenderId) -> Result<String, String> + Send + Sync>;

/// Optional app-supplied hook called when a `NativeView` is created so host-level shortcut actions
/// can be reserved ahead of focused WebViews.
pub type NativeViewReserveHook = Rc<dyn Fn(&NativeView)>;

/// Origin of an inline HTML preview card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HtmlFrameSource {
    ToolRender(HtmlRenderRef),
    MarkdownCode {
        title: SharedString,
        code: SharedString,
        initial_height: u32,
    },
}

impl HtmlFrameSource {
    pub fn initial_height(&self) -> u32 {
        match self {
            Self::ToolRender(render) => clamp_html_render_height(render.height),
            Self::MarkdownCode { initial_height, .. } => clamp_html_render_height(*initial_height),
        }
    }

    pub fn known_render_id(&self) -> Option<&HtmlRenderId> {
        match self {
            Self::ToolRender(render) => Some(&render.render_id),
            Self::MarkdownCode { .. } => None,
        }
    }
}

/// Unique key identifying one preview slot inside a specific `ChatView` instance.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct HtmlFrameKey {
    pub(crate) owner_id: EntityId,
    pub(crate) instance_key: SharedString,
}

/// Read-only render snapshot peeked by `ChatView` during `render()` without mutating manager state.
#[derive(Clone)]
pub enum HtmlFramePhase {
    Loading,
    Ready(NativeView),
    Unavailable(SharedString),
    Failed(SharedString),
}

#[derive(Clone)]
pub struct HtmlFrameSnapshot {
    pub phase: HtmlFramePhase,
    pub height_px: f32,
    pub raw_html: Option<SharedString>,
    pub render_id: Option<HtmlRenderId>,
}

/// Snapshot of GPUI `Theme` converted into CSS custom properties + opaque backing color.
#[derive(Clone, Debug)]
pub struct HtmlThemeSnapshot {
    pub fingerprint: u64,
    pub background: Hsla,
    pub theme: HtmlRenderTheme,
}

impl HtmlThemeSnapshot {
    pub fn from_theme(theme: &Theme) -> Self {
        let dark = theme.is_dark();
        let canvas_base = opaque_base(theme.bg_canvas, dark);
        let panel_base = composite_rgba(Rgba::from(theme.bg_panel), canvas_base);
        let sidebar_base = composite_rgba(Rgba::from(theme.bg_frame), canvas_base);
        let elevated_base = composite_rgba(Rgba::from(theme.bg_control), canvas_base);
        let code_base = composite_rgba(Rgba::from(theme.bg_code), canvas_base);
        let fg_primary = composite_rgba(Rgba::from(theme.fg_primary), canvas_base);
        let fg_muted = composite_rgba(Rgba::from(theme.fg_muted), canvas_base);
        let border_subtle = composite_rgba(Rgba::from(theme.border_subtle), canvas_base);
        let border_strong = composite_rgba(Rgba::from(theme.border_strong), canvas_base);
        let accent = composite_rgba(Rgba::from(theme.accent), canvas_base);
        let accent_fg = composite_rgba(Rgba::from(theme.accent_fg), accent);
        let danger = composite_rgba(Rgba::from(theme.danger), canvas_base);
        let warn = composite_rgba(Rgba::from(theme.warn), canvas_base);
        let ok = composite_rgba(Rgba::from(theme.ok), canvas_base);

        let bg_app_hex = rgba_hex(canvas_base);
        let bg_panel_hex = rgba_hex(panel_base);
        let bg_sidebar_hex = rgba_hex(sidebar_base);
        let bg_elevated_hex = rgba_hex(elevated_base);
        let code_bg_hex = rgba_hex(code_base);
        let fg_primary_hex = rgba_hex(fg_primary);
        let fg_muted_hex = rgba_hex(fg_muted);
        let border_subtle_hex = rgba_hex(border_subtle);
        let border_strong_hex = rgba_hex(border_strong);
        let accent_hex = rgba_hex(accent);
        let accent_fg_hex = rgba_hex(accent_fg);
        let danger_hex = rgba_hex(danger);
        let warn_hex = rgba_hex(warn);
        let ok_hex = rgba_hex(ok);

        let palette = if dark {
            DARK_CHART_PALETTE
        } else {
            LIGHT_CHART_PALETTE
        };

        let sans_font = build_font_stack(theme.ui_font_family.as_ref(), DEFAULT_SANS_FALLBACK);
        let mono_font = build_font_stack(theme.mono_font_family.as_ref(), DEFAULT_MONO_FALLBACK);

        let variables = vec![
            ("--background".to_string(), bg_app_hex.clone()),
            ("--foreground".to_string(), fg_primary_hex.clone()),
            ("--card".to_string(), bg_panel_hex.clone()),
            ("--card-foreground".to_string(), fg_primary_hex.clone()),
            ("--popover".to_string(), bg_panel_hex.clone()),
            ("--popover-foreground".to_string(), fg_primary_hex.clone()),
            ("--secondary".to_string(), bg_sidebar_hex.clone()),
            ("--secondary-foreground".to_string(), fg_primary_hex.clone()),
            ("--muted".to_string(), bg_elevated_hex.clone()),
            ("--muted-foreground".to_string(), fg_muted_hex.clone()),
            ("--border".to_string(), border_subtle_hex.clone()),
            ("--input".to_string(), border_strong_hex.clone()),
            ("--ring".to_string(), accent_hex.clone()),
            ("--primary".to_string(), accent_hex.clone()),
            ("--primary-foreground".to_string(), accent_fg_hex.clone()),
            ("--accent".to_string(), accent_hex.clone()),
            ("--accent-foreground".to_string(), accent_fg_hex),
            ("--destructive".to_string(), danger_hex),
            ("--warning".to_string(), warn_hex),
            ("--success".to_string(), ok_hex),
            ("--code-background".to_string(), code_bg_hex),
            ("--bg-app".to_string(), bg_app_hex),
            ("--bg-sidebar".to_string(), bg_sidebar_hex),
            ("--bg-panel".to_string(), bg_panel_hex),
            ("--bg-elevated".to_string(), bg_elevated_hex),
            ("--border-subtle".to_string(), border_subtle_hex),
            ("--border-strong".to_string(), border_strong_hex),
            ("--fg-primary".to_string(), fg_primary_hex),
            ("--fg-muted".to_string(), fg_muted_hex),
            ("--chart-1".to_string(), accent_hex),
            ("--chart-2".to_string(), palette[0].to_string()),
            ("--chart-3".to_string(), palette[1].to_string()),
            ("--chart-4".to_string(), palette[2].to_string()),
            ("--chart-5".to_string(), palette[3].to_string()),
            ("--chart-6".to_string(), palette[4].to_string()),
            ("--radius".to_string(), "0.5rem".to_string()),
            ("--font-sans".to_string(), sans_font),
            ("--font-mono".to_string(), mono_font),
        ];

        let mut fingerprint = FNV_OFFSET_BASIS;
        fnv_mix(&mut fingerprint, &[u8::from(dark)]);

        for (key, value) in &variables {
            fnv_mix(&mut fingerprint, key.as_bytes());
            fnv_mix(&mut fingerprint, value.as_bytes());
        }

        Self {
            fingerprint,
            background: Hsla::from(canvas_base),
            theme: HtmlRenderTheme {
                appearance: if dark {
                    HtmlRenderAppearance::Dark
                } else {
                    HtmlRenderAppearance::Light
                },
                variables,
            },
        }
    }
}

fn build_font_stack(primary: &str, fallback: &str) -> String {
    let trimmed = primary.trim();

    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("system") {
        return fallback.to_string();
    }

    let safe = trimmed.replace(['"', ';', '{', '}', '<', '>', '\\'], "");

    if safe.is_empty() {
        fallback.to_string()
    } else {
        format!("\"{safe}\", {fallback}")
    }
}

struct PreparedHtmlPayload {
    render_id: HtmlRenderId,
    raw_html: SharedString,
    bootstrapped_html: Arc<str>,
}

fn prepare_html_payload_off_thread(
    source: &HtmlFrameSource,
    loader: Option<&HtmlDocumentLoader>,
) -> Result<PreparedHtmlPayload, String> {
    match source {
        HtmlFrameSource::ToolRender(render) => {
            let loader = loader
                .ok_or_else(|| "HTML render storage loader is not configured.".to_string())?;
            let stored_html = loader(&render.render_id)?;

            if stored_html.trim().is_empty() {
                return Err("Stored HTML render is empty.".to_string());
            }

            let bootstrapped_html: Arc<str> = Arc::from(inject_html_render_bootstrap(&stored_html));

            Ok(PreparedHtmlPayload {
                render_id: render.render_id.clone(),
                raw_html: SharedString::from(stored_html),
                bootstrapped_html,
            })
        }
        HtmlFrameSource::MarkdownCode { code, .. } => {
            if code.trim().is_empty() {
                return Err("HTML code block is empty.".to_string());
            }
            if code.len() > MAX_MARKDOWN_HTML_BYTES {
                return Err(format!(
                    "HTML code block exceeds the {} KiB preview limit.",
                    MAX_MARKDOWN_HTML_BYTES / 1024
                ));
            }

            let bootstrapped_string = inject_html_render_bootstrap(code.as_ref());
            let mut hasher = Sha256::new();
            hasher.update(bootstrapped_string.as_bytes());
            let render_id = HtmlRenderId::from(hex::encode(hasher.finalize()));

            Ok(PreparedHtmlPayload {
                render_id,
                raw_html: code.clone(),
                bootstrapped_html: Arc::from(bootstrapped_string),
            })
        }
    }
}

enum ManagedPhase<R: PlatformWebViewRuntime> {
    Loading,
    Ready(R::Instance),
    Unavailable(SharedString),
    Failed(SharedString),
}

struct ManagedHtmlFrame<R: PlatformWebViewRuntime> {
    chat_id: ChatId,
    owner_id: EntityId,
    instance_key: SharedString,
    chat_view: WeakEntity<ChatView>,
    request_gen: u64,
    phase: ManagedPhase<R>,
    render_id: Option<HtmlRenderId>,
    registered_doc_id: Option<HtmlRenderId>,
    raw_html: Option<SharedString>,
    height_px: u32,
    governor: HtmlRenderHeightGovernor,
    pending_deferred_height: Option<f64>,
    last_link_open_at: Option<Instant>,
    last_used_seq: u64,
    _load_task: Option<Task<()>>,
    _bridge_task: Option<Task<()>>,
    _height_defer_task: Option<Task<()>>,
}

impl<R: PlatformWebViewRuntime> ManagedHtmlFrame<R> {
    fn snapshot(&self) -> HtmlFrameSnapshot {
        let phase = match &self.phase {
            ManagedPhase::Loading => HtmlFramePhase::Loading,
            ManagedPhase::Ready(instance) => match instance.native_view() {
                Some(nv) => HtmlFramePhase::Ready(nv),
                None => HtmlFramePhase::Failed(SharedString::new_static(
                    "Native WebView surface unavailable.",
                )),
            },
            ManagedPhase::Unavailable(msg) => HtmlFramePhase::Unavailable(msg.clone()),
            ManagedPhase::Failed(msg) => HtmlFramePhase::Failed(msg.clone()),
        };

        HtmlFrameSnapshot {
            phase,
            height_px: self.height_px as f32,
            raw_html: self.raw_html.clone(),
            render_id: self.render_id.clone(),
        }
    }

    fn teardown(&mut self, documents: &HtmlDocumentRegistry) {
        self._load_task = None;
        self._bridge_task = None;
        self._height_defer_task = None;

        if let ManagedPhase::Ready(mut instance) =
            mem::replace(&mut self.phase, ManagedPhase::Loading)
        {
            instance.destroy();
        }

        if let Some(doc_id) = self.registered_doc_id.take() {
            documents.release(&doc_id);
        }
    }
}

enum RuntimeSlot<R> {
    Idle,
    Initializing(Vec<oneshot::Sender<Result<(), WebViewCreateError>>>),
    Ready(R),
}

/// Core lifecycle manager parameterized on `PlatformWebViewBackend` so both production backends
/// and deterministic unit-test mocks execute the exact same state machine.
pub(crate) struct HtmlWebViewManagerCore<B: PlatformWebViewBackend> {
    runtime: RuntimeSlot<B::Runtime>,
    runtime_init_task: Option<Task<()>>,
    documents: Rc<HtmlDocumentRegistry>,
    frames: FxHashMap<HtmlFrameKey, ManagedHtmlFrame<B::Runtime>>,
    cached_heights: BoundedLru<HtmlRenderId, u32>,
    idle_grace: Duration,
    max_active_views: usize,
    next_request_gen: u64,
    next_lru_seq: u64,
    teardown_generation: u64,
    idle_teardown_task: Option<Task<()>>,
    last_theme_fingerprint: Option<u64>,
    temp_dir: Option<PathBuf>,
    reserve_hook: Option<NativeViewReserveHook>,
}

impl<B: PlatformWebViewBackend> HtmlWebViewManagerCore<B> {
    pub(crate) fn new(idle_grace: Duration, max_active_views: usize) -> Self {
        Self {
            runtime: RuntimeSlot::Idle,
            runtime_init_task: None,
            documents: Rc::new(HtmlDocumentRegistry::new()),
            frames: FxHashMap::default(),
            cached_heights: BoundedLru::new(MAX_CACHED_HTML_HEIGHTS),
            idle_grace,
            max_active_views: max_active_views.max(1),
            next_request_gen: 1,
            next_lru_seq: 1,
            teardown_generation: 0,
            idle_teardown_task: None,
            last_theme_fingerprint: None,
            temp_dir: None,
            reserve_hook: None,
        }
    }

    pub(crate) fn set_temp_dir(&mut self, temp_dir: Option<PathBuf>) {
        self.temp_dir = temp_dir;
    }

    pub(crate) fn set_reserve_hook(&mut self, hook: NativeViewReserveHook) {
        self.reserve_hook = Some(hook);
    }

    pub(crate) fn active_count(&self) -> usize {
        self.frames.len()
    }

    pub(crate) fn is_runtime_alive(&self) -> bool {
        matches!(self.runtime, RuntimeSlot::Ready(_))
    }

    fn runtime_mut(&mut self) -> Option<&mut B::Runtime> {
        match &mut self.runtime {
            RuntimeSlot::Ready(rt) => Some(rt),
            RuntimeSlot::Idle | RuntimeSlot::Initializing(_) => None,
        }
    }

    pub(crate) fn peek(
        &self,
        owner_id: EntityId,
        instance_key: &SharedString,
    ) -> Option<HtmlFrameSnapshot> {
        let key = HtmlFrameKey {
            owner_id,
            instance_key: instance_key.clone(),
        };
        self.frames.get(&key).map(ManagedHtmlFrame::snapshot)
    }

    pub(crate) fn peek_cached_height(&self, render_id: &HtmlRenderId) -> Option<u32> {
        self.cached_heights.peek(render_id).copied()
    }

    fn remember_height(&mut self, render_id: &HtmlRenderId, height: u32) {
        let clamped = clamp_html_render_height(height);
        let _ = self.cached_heights.insert(render_id.clone(), clamped, 0);
    }

    fn cancel_idle_teardown(&mut self) {
        self.teardown_generation = self.teardown_generation.wrapping_add(1);
        self.idle_teardown_task = None;
    }

    fn evict_lru_if_needed(&mut self) -> Vec<(WeakEntity<ChatView>, SharedString)> {
        let mut evicted_notifications = Vec::new();

        while self.frames.len() >= self.max_active_views {
            let Some(oldest_key) = self
                .frames
                .iter()
                .min_by_key(|(_, entry)| entry.last_used_seq)
                .map(|(k, _)| k.clone())
            else {
                break;
            };

            if let Some(mut evicted) = self.frames.remove(&oldest_key) {
                let evicted_key = evicted.instance_key.clone();
                let chat_view = evicted.chat_view.clone();
                evicted.teardown(&self.documents);
                evicted_notifications.push((chat_view, evicted_key));
            }
        }

        evicted_notifications
    }

    fn close_key(&mut self, key: &HtmlFrameKey) -> bool {
        if let Some(mut frame) = self.frames.remove(key) {
            frame.teardown(&self.documents);
            true
        } else {
            false
        }
    }

    fn release_matching(
        &mut self,
        mut predicate: impl FnMut(&ManagedHtmlFrame<B::Runtime>) -> bool,
    ) -> bool {
        let keys_to_remove: Vec<HtmlFrameKey> = self
            .frames
            .iter()
            .filter(|(_, v)| predicate(v))
            .map(|(k, _)| k.clone())
            .collect();

        if keys_to_remove.is_empty() {
            return false;
        }

        for key in keys_to_remove {
            if let Some(mut frame) = self.frames.remove(&key) {
                frame.teardown(&self.documents);
            }
        }

        true
    }

    fn sync_theme(&mut self, cx: &mut App) {
        if self.frames.is_empty() {
            return;
        }

        let snapshot = HtmlThemeSnapshot::from_theme(cx.theme());

        if self.last_theme_fingerprint == Some(snapshot.fingerprint) {
            return;
        }

        self.last_theme_fingerprint = Some(snapshot.fingerprint);
        let update_script = html_render_theme_update_script(&snapshot.theme);

        for frame in self.frames.values() {
            if let ManagedPhase::Ready(instance) = &frame.phase {
                instance.set_background(snapshot.background, cx);
                instance.eval_script(&update_script);
            }
        }
    }

    fn reload_key(&mut self, key: &HtmlFrameKey, cx: &App) {
        let Some(frame) = self.frames.get_mut(key) else {
            return;
        };
        let Some(render_id) = frame.render_id.clone() else {
            return;
        };

        let theme_snapshot = HtmlThemeSnapshot::from_theme(cx.theme());

        let reload_url = format!(
            "{}{}",
            html_render_url(render_id.as_str()),
            html_render_theme_fragment(&theme_snapshot.theme, true),
        );

        frame.governor = HtmlRenderHeightGovernor::new();
        frame.pending_deferred_height = None;
        frame._height_defer_task = None;

        if let ManagedPhase::Ready(instance) = &frame.phase {
            instance.reload(&reload_url);
        }
    }

    fn complete_idle_teardown(&mut self, expected_gen: u64) {
        if self.teardown_generation != expected_gen || !self.frames.is_empty() {
            return;
        }

        self.idle_teardown_task = None;

        if let RuntimeSlot::Ready(mut runtime) = mem::replace(&mut self.runtime, RuntimeSlot::Idle)
        {
            runtime.shutdown();
        }
    }
}

/// Process-wide GPUI global hosting the lazy HTML WebView lifecycle manager.
///
/// Deferred past app startup: `cx.try_global::<GlobalHtmlWebViewManager>()` stays `None` until the
/// user manually clicks Preview on an HTML frame.
struct GlobalHtmlWebViewManager {
    core: HtmlWebViewManagerCore<GlobalWebViewBackend>,
}

impl Global for GlobalHtmlWebViewManager {}

impl GlobalHtmlWebViewManager {
    fn ensure(cx: &mut App) -> &mut Self {
        if !cx.has_global::<Self>() {
            let idle_grace = cx
                .try_global::<HtmlWebViewConfig>()
                .map_or(DEFAULT_HTML_WEBVIEW_IDLE_GRACE, |cfg| cfg.idle_grace);
            let temp_dir = cx
                .try_global::<HtmlWebViewConfig>()
                .and_then(|cfg| cfg.temp_dir.clone());
            let reserve_hook = cx
                .try_global::<HtmlWebViewConfig>()
                .and_then(|cfg| cfg.reserve_hook.clone());
            let mut core = HtmlWebViewManagerCore::new(idle_grace, MAX_ACTIVE_HTML_WEBVIEWS);
            core.set_temp_dir(temp_dir);

            if let Some(hook) = reserve_hook {
                core.set_reserve_hook(hook);
            }

            cx.set_global(Self { core });
        }

        cx.global_mut::<Self>()
    }
}

/// Lightweight startup configuration stored without loading or initializing any WebView runtime.
struct HtmlWebViewConfig {
    idle_grace: Duration,
    temp_dir: Option<PathBuf>,
    reserve_hook: Option<NativeViewReserveHook>,
}

impl Global for HtmlWebViewConfig {}

/// Configures idle teardown grace, optional application `Temp` directory for WebView runtime
/// profiles, and an optional hook that calls `NativeView::reserve_action::<A>()` on every created
/// HTML WebView so host shortcuts keep priority while a WebView has keyboard focus.
///
/// Calling this never loads or initializes any WebView library.
pub fn configure_html_webview_host(
    idle_grace: Option<Duration>,
    temp_dir: Option<PathBuf>,
    reserve_hook: Option<NativeViewReserveHook>,
    cx: &mut App,
) {
    let grace = idle_grace.unwrap_or(DEFAULT_HTML_WEBVIEW_IDLE_GRACE);

    cx.set_global(HtmlWebViewConfig {
        idle_grace: grace,
        temp_dir: temp_dir.clone(),
        reserve_hook: reserve_hook.clone(),
    });

    if cx.has_global::<GlobalHtmlWebViewManager>() {
        let mgr = cx.global_mut::<GlobalHtmlWebViewManager>();
        mgr.core.idle_grace = grace;
        mgr.core.set_temp_dir(temp_dir);
        if let Some(hook) = reserve_hook {
            mgr.core.set_reserve_hook(hook);
        }
    }
}

/// Removes stale `webview2-*` runtime profile directories left behind by previous processes inside
/// the app `Temp` directory. Must be called from a background thread; never creates `temp_dir` or
/// loads any WebView library.
pub fn cleanup_stale_html_webview_temp_dirs(temp_dir: &Path) {
    let Ok(entries) = fs::read_dir(temp_dir) else {
        return;
    };

    let current_pid_prefix = format!("{WEBVIEW2_TEMP_DIR_PREFIX}{}-", process::id());

    for entry in entries.flatten() {
        let file_name = entry.file_name();

        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !name.starts_with(WEBVIEW2_TEMP_DIR_PREFIX) || name.starts_with(&current_pid_prefix) {
            continue;
        }
        if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }

        let _ = fs::remove_dir_all(entry.path());
    }
}

/// Read-only peek safe during `ChatView::render()`. Returns `None` if no preview is active.
pub fn peek_html_frame(
    owner_id: EntityId,
    instance_key: &SharedString,
    cx: &App,
) -> Option<HtmlFrameSnapshot> {
    cx.try_global::<GlobalHtmlWebViewManager>()
        .and_then(|mgr| mgr.core.peek(owner_id, instance_key))
}

/// Read-only LRU height lookup safe during `ChatView::render()`.
pub fn peek_cached_html_height(render_id: &HtmlRenderId, cx: &App) -> Option<u32> {
    cx.try_global::<GlobalHtmlWebViewManager>()
        .and_then(|mgr| mgr.core.peek_cached_height(render_id))
}

/// Returns how many inline HTML preview frames are currently open across all tabs.
pub fn active_html_webview_count(cx: &App) -> usize {
    cx.try_global::<GlobalHtmlWebViewManager>()
        .map_or(0, |mgr| mgr.core.active_count())
}

/// Returns whether the underlying platform WebView runtime/process pool is currently alive.
pub fn is_html_webview_runtime_alive(cx: &App) -> bool {
    cx.try_global::<GlobalHtmlWebViewManager>()
        .is_some_and(|mgr| mgr.core.is_runtime_alive())
}

/// Opens (or reloads if failed) a single inline HTML preview frame on manual user click.
#[allow(clippy::too_many_arguments)]
pub fn open_html_preview(
    owner_id: EntityId,
    chat_id: ChatId,
    instance_key: SharedString,
    source: HtmlFrameSource,
    loader: Option<HtmlDocumentLoader>,
    chat_view: WeakEntity<ChatView>,
    window_handle: AnyWindowHandle,
    cx: &mut App,
) {
    let key = HtmlFrameKey {
        owner_id,
        instance_key: instance_key.clone(),
    };

    let (request_gen, evicted, temp_dir) = {
        let mgr = GlobalHtmlWebViewManager::ensure(cx);
        mgr.core.cancel_idle_teardown();

        if mgr.core.frames.contains_key(&key) {
            mgr.core.close_key(&key);
        }

        let evicted = mgr.core.evict_lru_if_needed();

        let request_gen = mgr.core.next_request_gen;
        mgr.core.next_request_gen = mgr.core.next_request_gen.wrapping_add(1);
        let lru_seq = mgr.core.next_lru_seq;
        mgr.core.next_lru_seq = mgr.core.next_lru_seq.wrapping_add(1);
        let initial_height = source
            .known_render_id()
            .and_then(|id| mgr.core.peek_cached_height(id))
            .unwrap_or_else(|| source.initial_height());

        let initial_raw_html = match &source {
            HtmlFrameSource::MarkdownCode { code, .. } => Some(code.clone()),
            HtmlFrameSource::ToolRender(_) => None,
        };

        let entry = ManagedHtmlFrame {
            chat_id,
            owner_id,
            instance_key: instance_key.clone(),
            chat_view: chat_view.clone(),
            request_gen,
            phase: ManagedPhase::Loading,
            render_id: source.known_render_id().cloned(),
            registered_doc_id: None,
            raw_html: initial_raw_html,
            height_px: initial_height,
            governor: HtmlRenderHeightGovernor::new(),
            pending_deferred_height: None,
            last_link_open_at: None,
            last_used_seq: lru_seq,
            _load_task: None,
            _bridge_task: None,
            _height_defer_task: None,
        };
        mgr.core.frames.insert(key.clone(), entry);

        (request_gen, evicted, mgr.core.temp_dir.clone())
    };

    for (evicted_view, evicted_key) in evicted {
        cx.defer(move |cx| {
            let _ = evicted_view.update(cx, |view, cx| {
                view.on_html_preview_evicted(&evicted_key, cx);
            });
        });
    }

    let use_mock = cx
        .try_global::<HtmlWebViewUseMockBackend>()
        .is_some_and(|flag| flag.0);

    let bg_task = cx.background_spawn(async move {
        let prepared = prepare_html_payload_off_thread(&source, loader.as_ref());

        let backend_ready = if use_mock {
            Ok(())
        } else {
            ActiveWebViewBackend::prepare_off_thread(temp_dir.as_deref())
        };

        (prepared, backend_ready)
    });

    let task_key = key.clone();

    let load_task = cx.spawn(async move |cx| {
        let (prepared, backend_ready) = bg_task.await;

        let Some(runtime_wait) = cx.update(|cx| {
            begin_runtime_init_for_preview(&task_key, request_gen, prepared, backend_ready, cx)
        }) else {
            return;
        };
        if let Err(err) = runtime_wait.resolve().await {
            cx.update(|cx| fail_html_preview(&task_key, request_gen, err, cx));
            return;
        }
        let Some((pending_create, bridge_rx)) = cx.update(|cx| {
            begin_instance_create_for_preview(&task_key, request_gen, window_handle, cx)
        }) else {
            return;
        };

        let pending_result = pending_create.resolve().await;

        cx.update(|cx| {
            finish_instance_attach_for_preview(
                task_key,
                request_gen,
                pending_result,
                bridge_rx,
                window_handle,
                cx,
            );
        });
    });

    if cx.has_global::<GlobalHtmlWebViewManager>()
        && let Some(entry) = cx
            .global_mut::<GlobalHtmlWebViewManager>()
            .core
            .frames
            .get_mut(&key)
        && entry.request_gen == request_gen
    {
        entry._load_task = Some(load_task);
    }
}

fn begin_runtime_init_for_preview(
    key: &HtmlFrameKey,
    request_gen: u64,
    prepared: Result<PreparedHtmlPayload, String>,
    backend_ready: Result<(), WebViewCreateError>,
    cx: &mut App,
) -> Option<PendingCreate<()>> {
    if !cx.has_global::<GlobalHtmlWebViewManager>() {
        return None;
    }

    let (chat_view, instance_key) = {
        let mgr = cx.global::<GlobalHtmlWebViewManager>();
        let entry = mgr.core.frames.get(key)?;
        if entry.request_gen != request_gen {
            return None;
        }
        (entry.chat_view.clone(), entry.instance_key.clone())
    };

    let payload = match prepared {
        Ok(payload) => payload,
        Err(error_msg) => {
            fail_html_preview(
                key,
                request_gen,
                WebViewCreateError::Failed(SharedString::from(error_msg)),
                cx,
            );

            return None;
        }
    };

    let raw_shared = payload.raw_html;

    if let Err(err) = backend_ready {
        {
            let mgr = cx.global_mut::<GlobalHtmlWebViewManager>();

            if let Some(entry) = mgr.core.frames.get_mut(key)
                && entry.request_gen == request_gen
            {
                entry.render_id = Some(payload.render_id);
                entry.raw_html = Some(raw_shared);
                entry._load_task = None;
                entry.phase = match err {
                    WebViewCreateError::Unavailable(msg) => ManagedPhase::Unavailable(msg),
                    WebViewCreateError::Failed(msg) => ManagedPhase::Failed(msg),
                };
            }
        }

        notify_chat_view_row(&chat_view, &instance_key, cx);

        return None;
    }

    {
        let mgr = cx.global_mut::<GlobalHtmlWebViewManager>();
        let render_id = payload.render_id;
        mgr.core
            .documents
            .acquire(render_id.clone(), payload.bootstrapped_html);
        let cached_height = mgr.core.peek_cached_height(&render_id);

        if let Some(entry) = mgr.core.frames.get_mut(key)
            && entry.request_gen == request_gen
        {
            entry.render_id = Some(render_id.clone());
            entry.registered_doc_id = Some(render_id);
            entry.raw_html = Some(raw_shared);
            if let Some(h) = cached_height {
                entry.height_px = h;
            }
        }
    }

    Some(ensure_runtime_initializing(cx))
}

fn ensure_runtime_initializing(cx: &mut App) -> PendingCreate<()> {
    let background_executor = cx.background_executor().clone();
    let use_mock = cx
        .try_global::<HtmlWebViewUseMockBackend>()
        .is_some_and(|flag| flag.0);

    let init_rx = {
        let mgr = cx.global_mut::<GlobalHtmlWebViewManager>();
        let temp_dir = mgr.core.temp_dir.clone();

        match &mut mgr.core.runtime {
            RuntimeSlot::Ready(_) => return PendingCreate::Ready(Ok(())),
            RuntimeSlot::Initializing(waiters) => {
                let (tx, rx) = oneshot::channel();
                waiters.push(tx);
                return PendingCreate::Pending(rx);
            }
            RuntimeSlot::Idle => {
                if use_mock {
                    mgr.core.runtime =
                        RuntimeSlot::Ready(SwitchableWebViewRuntime::Mock(TestMockWebViewRuntime));
                    return PendingCreate::Ready(Ok(()));
                }

                match GlobalWebViewBackend::init_runtime(background_executor, temp_dir) {
                    PendingCreate::Ready(Ok(runtime)) => {
                        mgr.core.runtime = RuntimeSlot::Ready(runtime);
                        return PendingCreate::Ready(Ok(()));
                    }
                    PendingCreate::Ready(Err(err)) => return PendingCreate::Ready(Err(err)),
                    PendingCreate::Pending(rx) => {
                        let (waiter_tx, waiter_rx) = oneshot::channel();
                        mgr.core.runtime = RuntimeSlot::Initializing(vec![waiter_tx]);
                        (PendingCreate::Pending(rx), waiter_rx)
                    }
                    PendingCreate::Mapped(fut) => {
                        let (waiter_tx, waiter_rx) = oneshot::channel();
                        mgr.core.runtime = RuntimeSlot::Initializing(vec![waiter_tx]);
                        (PendingCreate::Mapped(fut), waiter_rx)
                    }
                }
            }
        }
    };

    let (runtime_pending, waiter_rx) = init_rx;

    let init_task = cx.spawn(async move |cx| {
        let outcome = runtime_pending.resolve().await;

        cx.update(|cx| {
            if !cx.has_global::<GlobalHtmlWebViewManager>() {
                return;
            }

            let (waiters, waiter_result, became_ready_while_empty) = {
                let mgr = cx.global_mut::<GlobalHtmlWebViewManager>();
                mgr.core.runtime_init_task = None;

                let (next_slot, waiter_result, ready) = match outcome {
                    Ok(runtime) => (RuntimeSlot::Ready(runtime), Ok(()), true),
                    Err(err) => (RuntimeSlot::Idle, Err(err), false),
                };

                let prev = mem::replace(&mut mgr.core.runtime, next_slot);

                let waiters = match prev {
                    RuntimeSlot::Initializing(waiters) => waiters,
                    RuntimeSlot::Idle | RuntimeSlot::Ready(_) => Vec::new(),
                };

                (waiters, waiter_result, ready && mgr.core.frames.is_empty())
            };

            for waiter in waiters {
                let _ = waiter.send(waiter_result.clone());
            }

            if became_ready_while_empty {
                schedule_global_idle_teardown_if_empty(cx);
            }
        });
    });

    cx.global_mut::<GlobalHtmlWebViewManager>()
        .core
        .runtime_init_task = Some(init_task);

    PendingCreate::Pending(waiter_rx)
}

type PendingBackendCreate = PendingCreate<
    <<GlobalWebViewBackend as PlatformWebViewBackend>::Runtime as PlatformWebViewRuntime>::Pending,
>;

fn begin_instance_create_for_preview(
    key: &HtmlFrameKey,
    request_gen: u64,
    window_handle: AnyWindowHandle,
    cx: &mut App,
) -> Option<(PendingBackendCreate, mpsc::UnboundedReceiver<String>)> {
    if !cx.has_global::<GlobalHtmlWebViewManager>() {
        return None;
    }

    let theme_snapshot = HtmlThemeSnapshot::from_theme(cx.theme());

    let (documents, render_id, current_height) = {
        let mgr = cx.global_mut::<GlobalHtmlWebViewManager>();
        mgr.core.last_theme_fingerprint = Some(theme_snapshot.fingerprint);
        let entry = mgr.core.frames.get(key)?;

        if entry.request_gen != request_gen {
            return None;
        }

        let render_id = entry.render_id.clone()?;
        (Rc::clone(&mgr.core.documents), render_id, entry.height_px)
    };

    let initial_url = format!(
        "{}{}",
        html_render_url(render_id.as_str()),
        html_render_theme_fragment(&theme_snapshot.theme, true),
    );

    let (bridge_tx, bridge_rx) = mpsc::unbounded();

    let create_params = WebViewCreateParams {
        render_id,
        initial_url,
        background: theme_snapshot.background,
        allow_internal_scroll: current_height >= HTML_RENDER_MAX_HEIGHT,
        bridge_tx,
        documents,
    };

    let started = window_handle.update(cx, |_, window, cx| {
        cx.update_global::<GlobalHtmlWebViewManager, _>(|mgr, cx| {
            let Some(runtime) = mgr.core.runtime_mut() else {
                return PendingCreate::Ready(Err(WebViewCreateError::Failed(
                    SharedString::new_static(
                        "WebView runtime shut down before creation completed.",
                    ),
                )));
            };

            runtime.begin_create_instance(create_params, window, cx)
        })
    });

    let pending_create = match started {
        Ok(pending) => pending,
        Err(_) => PendingCreate::Ready(Err(WebViewCreateError::Failed(SharedString::new_static(
            "Target window closed before HTML preview finished loading.",
        )))),
    };

    Some((pending_create, bridge_rx))
}

fn finish_instance_attach_for_preview(
    key: HtmlFrameKey,
    request_gen: u64,
    pending_result: Result<
        <<GlobalWebViewBackend as PlatformWebViewBackend>::Runtime as PlatformWebViewRuntime>::Pending,
        WebViewCreateError,
    >,
    bridge_rx: mpsc::UnboundedReceiver<String>,
    window_handle: AnyWindowHandle,
    cx: &mut App,
) {
    if !cx.has_global::<GlobalHtmlWebViewManager>() {
        if let Ok(pending) = pending_result {
            pending.cancel();
        }
        return;
    }

    let (chat_view, instance_key, reserve_hook) = {
        let mgr = cx.global_mut::<GlobalHtmlWebViewManager>();

        let Some(entry) = mgr.core.frames.get_mut(&key) else {
            if let Ok(pending) = pending_result {
                pending.cancel();
            }
            return;
        };
        if entry.request_gen != request_gen {
            if let Ok(pending) = pending_result {
                pending.cancel();
            }
            return;
        }

        entry._load_task = None;

        (
            entry.chat_view.clone(),
            entry.instance_key.clone(),
            mgr.core.reserve_hook.clone(),
        )
    };

    let instance_result = match pending_result {
        Ok(pending) => {
            // Keep ownership in an Option so `cancel()` runs if the window closed before attach.
            let mut slot = Some(pending);

            let attached = window_handle.update(cx, |_, window, cx| {
                slot.take()
                    .expect("pending instance present")
                    .attach(window, cx)
            });

            match attached {
                Ok(res) => res,
                Err(_) => {
                    if let Some(pending) = slot.take() {
                        pending.cancel();
                    }
                    Err(WebViewCreateError::Failed(SharedString::new_static(
                        "Target window closed before HTML preview finished attaching.",
                    )))
                }
            }
        }
        Err(err) => Err(err),
    };

    match instance_result {
        Ok(mut instance) => {
            if let Some(hook) = &reserve_hook
                && let Some(nv) = instance.native_view()
            {
                hook(&nv);
            }

            let still_active = {
                let mgr = cx.global_mut::<GlobalHtmlWebViewManager>();

                if let Some(entry) = mgr.core.frames.get_mut(&key)
                    && entry.request_gen == request_gen
                {
                    entry.phase = ManagedPhase::Ready(instance);
                    true
                } else {
                    instance.destroy();
                    false
                }
            };

            if still_active {
                let bridge_task = spawn_bridge_listener(key.clone(), request_gen, bridge_rx, cx);

                if let Some(entry) = cx
                    .global_mut::<GlobalHtmlWebViewManager>()
                    .core
                    .frames
                    .get_mut(&key)
                    && entry.request_gen == request_gen
                {
                    entry._bridge_task = Some(bridge_task);
                }
            }
        }
        Err(err) => {
            fail_html_preview(&key, request_gen, err, cx);
            return;
        }
    }

    notify_chat_view_row(&chat_view, &instance_key, cx);
}

fn fail_html_preview(key: &HtmlFrameKey, request_gen: u64, err: WebViewCreateError, cx: &mut App) {
    if !cx.has_global::<GlobalHtmlWebViewManager>() {
        return;
    }

    let notify_target = {
        let mgr = cx.global_mut::<GlobalHtmlWebViewManager>();

        let Some(entry) = mgr.core.frames.get_mut(key) else {
            return;
        };
        if entry.request_gen != request_gen {
            return;
        }

        entry._load_task = None;

        if let Some(doc_id) = entry.registered_doc_id.take() {
            mgr.core.documents.release(&doc_id);
        }

        entry.phase = match err {
            WebViewCreateError::Unavailable(msg) => ManagedPhase::Unavailable(msg),
            WebViewCreateError::Failed(msg) => ManagedPhase::Failed(msg),
        };

        (entry.chat_view.clone(), entry.instance_key.clone())
    };

    notify_chat_view_row(&notify_target.0, &notify_target.1, cx);
}

enum PreparedHtmlBridgeMessage {
    SizeChanged {
        height: f64,
    },
    OpenLink {
        url: String,
    },
    OpenImage {
        images: Vec<ImageGalleryItem>,
        index: usize,
    },
}

fn prepare_bridge_message_off_thread(raw_json: &str) -> Option<PreparedHtmlBridgeMessage> {
    let value = serde_json::from_str::<Value>(raw_json).ok()?;

    match parse_html_bridge_message(&value)? {
        HtmlBridgeMessage::SizeChanged { height } => {
            Some(PreparedHtmlBridgeMessage::SizeChanged { height })
        }
        HtmlBridgeMessage::OpenLink { url } => Some(PreparedHtmlBridgeMessage::OpenLink { url }),
        HtmlBridgeMessage::OpenImage { images, index } => {
            Some(PreparedHtmlBridgeMessage::OpenImage {
                images: bridge_images_to_gallery(images),
                index,
            })
        }
    }
}

fn spawn_bridge_listener(
    key: HtmlFrameKey,
    request_gen: u64,
    mut raw_rx: mpsc::UnboundedReceiver<String>,
    cx: &mut App,
) -> Task<()> {
    let bg = cx.background_executor().clone();
    let (parsed_tx, mut parsed_rx) = mpsc::unbounded();

    // Parse raw WebView JSON, validate data URIs, and precompute `ContentDigest` strictly in FIFO
    // order on a background task so native callbacks and the UI thread stay non-blocking.
    let parser_task = bg.spawn(async move {
        while let Some(raw_json) = raw_rx.next().await {
            if let Some(prepared) = prepare_bridge_message_off_thread(&raw_json)
                && parsed_tx.unbounded_send(prepared).is_err()
            {
                break;
            }
        }
    });

    cx.spawn(async move |cx| {
        let _parser_task = parser_task;

        while let Some(msg) = parsed_rx.next().await {
            let keep_going = cx.update(|cx| handle_bridge_message(&key, request_gen, msg, cx));
            if !keep_going {
                break;
            }
        }
    })
}

fn handle_bridge_message(
    key: &HtmlFrameKey,
    request_gen: u64,
    msg: PreparedHtmlBridgeMessage,
    cx: &mut App,
) -> bool {
    if !cx.has_global::<GlobalHtmlWebViewManager>() {
        return false;
    }

    match msg {
        PreparedHtmlBridgeMessage::SizeChanged { height } => {
            apply_reported_height(key, request_gen, height, cx)
        }
        PreparedHtmlBridgeMessage::OpenLink { url } => {
            let chat_view = {
                let mgr = cx.global_mut::<GlobalHtmlWebViewManager>();

                let Some(entry) = mgr.core.frames.get_mut(key) else {
                    return false;
                };
                if entry.request_gen != request_gen {
                    return false;
                }

                let now = Instant::now();

                if entry
                    .last_link_open_at
                    .is_some_and(|prev| now.saturating_duration_since(prev) < LINK_OPEN_COOLDOWN)
                {
                    return true;
                }

                entry.last_link_open_at = Some(now);

                entry.chat_view.clone()
            };

            let _ = chat_view.update(cx, |_, cx| {
                cx.emit(ChatViewEvent::OpenUrl(SharedString::from(url)));
            });

            true
        }
        PreparedHtmlBridgeMessage::OpenImage { images, index } => {
            let chat_view = {
                let mgr = cx.global::<GlobalHtmlWebViewManager>();

                let Some(entry) = mgr.core.frames.get(key) else {
                    return false;
                };
                if entry.request_gen != request_gen {
                    return false;
                }

                entry.chat_view.clone()
            };

            if !images.is_empty() {
                let initial_index = index.min(images.len().saturating_sub(1));

                let _ = chat_view.update(cx, |_, cx| {
                    cx.emit(ChatViewEvent::OpenImageLightbox(ImageLightboxRequest {
                        images,
                        initial_index,
                    }));
                });
            }

            true
        }
    }
}

fn bridge_images_to_gallery(images: Vec<HtmlBridgeImageItem>) -> Vec<ImageGalleryItem> {
    images
        .into_iter()
        .map(|entry| ImageGalleryItem {
            source: ImageSourceRef::data_uri(entry.src),
            label: SharedString::from(entry.name),
            alt: None,
            authored_width_px: None,
            authored_height_px: None,
        })
        .collect()
}

fn apply_reported_height(
    key: &HtmlFrameKey,
    request_gen: u64,
    reported_height: f64,
    cx: &mut App,
) -> bool {
    let now = now_ms();

    let (decision, chat_view, instance_key) = {
        let mgr = cx.global_mut::<GlobalHtmlWebViewManager>();

        let Some(entry) = mgr.core.frames.get_mut(key) else {
            return false;
        };
        if entry.request_gen != request_gen {
            return false;
        }

        entry.pending_deferred_height = Some(reported_height);
        let decision = entry.governor.decide(reported_height, now);
        let chat_view = entry.chat_view.clone();
        let instance_key = entry.instance_key.clone();

        match decision {
            HtmlRenderHeightDecision::Apply(applied) => {
                entry.pending_deferred_height = None;
                entry._height_defer_task = None;
                entry.height_px = applied;

                if let ManagedPhase::Ready(instance) = &entry.phase {
                    instance.set_allow_internal_scroll(applied >= HTML_RENDER_MAX_HEIGHT);
                }
                if let Some(render_id) = entry.render_id.clone() {
                    mgr.core.remember_height(&render_id, applied);
                }
            }
            HtmlRenderHeightDecision::Defer { .. } | HtmlRenderHeightDecision::Ignore => {}
        }

        (decision, chat_view, instance_key)
    };

    match decision {
        HtmlRenderHeightDecision::Apply(_) => {
            notify_chat_view_row(&chat_view, &instance_key, cx);
        }
        HtmlRenderHeightDecision::Defer { retry_in_ms } => {
            let defer_key = key.clone();
            let delay = Duration::from_millis(retry_in_ms);

            let task = cx.spawn(async move |cx| {
                cx.background_executor().timer(delay).await;

                cx.update(|cx| {
                    if !cx.has_global::<GlobalHtmlWebViewManager>() {
                        return;
                    }

                    let pending = cx
                        .global::<GlobalHtmlWebViewManager>()
                        .core
                        .frames
                        .get(&defer_key)
                        .filter(|entry| entry.request_gen == request_gen)
                        .and_then(|entry| entry.pending_deferred_height);

                    if let Some(height) = pending {
                        apply_reported_height(&defer_key, request_gen, height, cx);
                    }
                });
            });

            if let Some(entry) = cx
                .global_mut::<GlobalHtmlWebViewManager>()
                .core
                .frames
                .get_mut(key)
                && entry.request_gen == request_gen
            {
                entry._height_defer_task = Some(task);
            }
        }
        HtmlRenderHeightDecision::Ignore => {}
    }

    true
}

fn notify_chat_view_row(
    chat_view: &WeakEntity<ChatView>,
    instance_key: &SharedString,
    cx: &mut App,
) {
    let key = instance_key.clone();
    let weak = chat_view.clone();

    cx.defer(move |cx| {
        let _ = weak.update(cx, |view, cx| {
            view.remeasure_html_preview_row(&key, cx);
        });
    });
}

/// Reloads an active HTML preview frame in place using the current host theme.
pub fn reload_html_preview(owner_id: EntityId, instance_key: &SharedString, cx: &mut App) {
    if !cx.has_global::<GlobalHtmlWebViewManager>() {
        return;
    }

    let key = HtmlFrameKey {
        owner_id,
        instance_key: instance_key.clone(),
    };
    cx.update_global::<GlobalHtmlWebViewManager, _>(|mgr, cx| {
        mgr.core.reload_key(&key, cx);
    });
}

/// Immediately closes one preview instance and arms the global idle grace teardown timer if no
/// active previews remain anywhere.
pub fn close_html_preview(owner_id: EntityId, instance_key: &SharedString, cx: &mut App) -> bool {
    if !cx.has_global::<GlobalHtmlWebViewManager>() {
        return false;
    }

    let key = HtmlFrameKey {
        owner_id,
        instance_key: instance_key.clone(),
    };
    let removed = cx
        .global_mut::<GlobalHtmlWebViewManager>()
        .core
        .close_key(&key);

    if removed {
        schedule_global_idle_teardown_if_empty(cx);
    }

    removed
}

/// Immediately destroys all preview instances owned by one `ChatView` entity (e.g. on `on_release`).
pub fn release_owner_html_previews(owner_id: EntityId, cx: &mut App) {
    if !cx.has_global::<GlobalHtmlWebViewManager>() {
        return;
    }

    let removed = cx
        .global_mut::<GlobalHtmlWebViewManager>()
        .core
        .release_matching(|entry| entry.owner_id == owner_id);

    if removed {
        schedule_global_idle_teardown_if_empty(cx);
    }
}

/// Immediately destroys all preview instances belonging to `chat_id` (e.g. when closing,
/// hibernating, or LRU-evicting a chat tab) and arms the idle grace timer when zero previews remain.
pub fn release_chat_html_previews(chat_id: &ChatId, cx: &mut App) {
    if !cx.has_global::<GlobalHtmlWebViewManager>() {
        return;
    }

    let removed = cx
        .global_mut::<GlobalHtmlWebViewManager>()
        .core
        .release_matching(|entry| &entry.chat_id == chat_id);

    if removed {
        schedule_global_idle_teardown_if_empty(cx);
    }
}

/// Pushes updated theme CSS custom properties into all currently active WebViews in place.
/// Zero-cost no-op when no previews are open.
pub fn sync_html_webview_theme(cx: &mut App) {
    if !cx.has_global::<GlobalHtmlWebViewManager>() {
        return;
    }
    if cx
        .global::<GlobalHtmlWebViewManager>()
        .core
        .frames
        .is_empty()
    {
        return;
    }

    cx.update_global::<GlobalHtmlWebViewManager, _>(|mgr, cx| {
        mgr.core.sync_theme(cx);
    });
}

fn schedule_global_idle_teardown_if_empty(cx: &mut App) {
    if !cx.has_global::<GlobalHtmlWebViewManager>() {
        return;
    }

    let (should_schedule, grace, expected_gen) = {
        let mgr = cx.global_mut::<GlobalHtmlWebViewManager>();
        if !mgr.core.frames.is_empty() || !mgr.core.is_runtime_alive() {
            return;
        }
        mgr.core.teardown_generation = mgr.core.teardown_generation.wrapping_add(1);
        (true, mgr.core.idle_grace, mgr.core.teardown_generation)
    };

    if !should_schedule {
        return;
    }

    let timer_task = cx.spawn(async move |cx| {
        if !grace.is_zero() {
            cx.background_executor().timer(grace).await;
        }

        cx.update(|cx| {
            if cx.has_global::<GlobalHtmlWebViewManager>() {
                cx.global_mut::<GlobalHtmlWebViewManager>()
                    .core
                    .complete_idle_teardown(expected_gen);
            }
        });
    });

    cx.global_mut::<GlobalHtmlWebViewManager>()
        .core
        .idle_teardown_task = Some(timer_task);
}

/// Returns true when a Markdown fenced code block language identifies an HTML document/snippet.
pub fn is_html_language(language: Option<&SharedString>) -> bool {
    language.is_some_and(|lang| {
        let trimmed = lang.trim();
        trimmed.eq_ignore_ascii_case("html") || trimmed.eq_ignore_ascii_case("htm")
    })
}

/// Default initial height for previewed Markdown ```` ```html ```` fenced code blocks.
pub const MARKDOWN_HTML_INITIAL_HEIGHT: u32 = HTML_RENDER_DEFAULT_HEIGHT;

#[cfg(test)]
mod tests {
    use std::env;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::executor::block_on;
    use gpui::{AppContext, BackgroundExecutor, TestAppContext, Window, WindowAppearance};
    use nmd_ui::Theme;

    use super::*;

    static MOCK_INIT_CALLS: AtomicUsize = AtomicUsize::new(0);
    static MOCK_SHUTDOWN_CALLS: AtomicUsize = AtomicUsize::new(0);
    static MOCK_DESTROY_CALLS: AtomicUsize = AtomicUsize::new(0);
    static MOCK_EVAL_CALLS: AtomicUsize = AtomicUsize::new(0);
    static MOCK_RELOAD_CALLS: AtomicUsize = AtomicUsize::new(0);

    fn reset_mock_counters() {
        MOCK_INIT_CALLS.store(0, Ordering::SeqCst);
        MOCK_SHUTDOWN_CALLS.store(0, Ordering::SeqCst);
        MOCK_DESTROY_CALLS.store(0, Ordering::SeqCst);
        MOCK_EVAL_CALLS.store(0, Ordering::SeqCst);
        MOCK_RELOAD_CALLS.store(0, Ordering::SeqCst);
    }

    struct MockBackend;

    struct MockRuntime;

    struct MockInstance {
        destroyed: bool,
    }

    struct MockPendingInstance(MockInstance);

    impl PlatformPendingWebViewInstance for MockPendingInstance {
        type Instance = MockInstance;

        fn attach(
            self,
            _window: &mut Window,
            _cx: &mut App,
        ) -> Result<Self::Instance, WebViewCreateError> {
            Ok(self.0)
        }

        fn cancel(mut self) {
            self.0.destroy();
        }
    }

    impl PlatformWebViewBackend for MockBackend {
        type Runtime = MockRuntime;

        fn prepare_off_thread(_temp_dir: Option<&Path>) -> Result<(), WebViewCreateError> {
            Ok(())
        }

        fn init_runtime(
            _background_executor: BackgroundExecutor,
            _temp_dir: Option<PathBuf>,
        ) -> PendingCreate<Self::Runtime> {
            MOCK_INIT_CALLS.fetch_add(1, Ordering::SeqCst);
            PendingCreate::Ready(Ok(MockRuntime))
        }
    }

    impl PlatformWebViewRuntime for MockRuntime {
        type Instance = MockInstance;

        type Pending = MockPendingInstance;

        fn begin_create_instance(
            &mut self,
            _params: WebViewCreateParams,
            _window: &mut Window,
            _cx: &mut App,
        ) -> PendingCreate<Self::Pending> {
            PendingCreate::Ready(Ok(MockPendingInstance(MockInstance { destroyed: false })))
        }

        fn shutdown(&mut self) {
            MOCK_SHUTDOWN_CALLS.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl PlatformWebViewInstance for MockInstance {
        fn native_view(&self) -> Option<NativeView> {
            None
        }

        fn set_background(&self, _color: Hsla, _cx: &mut App) {}

        fn set_allow_internal_scroll(&self, _allow: bool) {}

        fn eval_script(&self, _script: &str) {
            MOCK_EVAL_CALLS.fetch_add(1, Ordering::SeqCst);
        }

        fn reload(&self, _url: &str) {
            MOCK_RELOAD_CALLS.fetch_add(1, Ordering::SeqCst);
        }

        fn destroy(&mut self) {
            if !self.destroyed {
                self.destroyed = true;
                MOCK_DESTROY_CALLS.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    fn insert_mock_frame(
        mgr: &mut HtmlWebViewManagerCore<MockBackend>,
        owner_id: EntityId,
        chat_id: &str,
        instance_key: &str,
        render_id_hex: &str,
        background_executor: BackgroundExecutor,
    ) -> HtmlFrameKey {
        mgr.cancel_idle_teardown();
        let _ = mgr.evict_lru_if_needed();

        if !mgr.is_runtime_alive() {
            let runtime = match MockBackend::init_runtime(background_executor, None) {
                PendingCreate::Ready(Ok(rt)) => rt,
                _ => panic!("init mock runtime"),
            };

            mgr.runtime = RuntimeSlot::Ready(runtime);
        }

        let seq = mgr.next_lru_seq;
        mgr.next_lru_seq += 1;
        let render_id = HtmlRenderId::from(render_id_hex);
        mgr.documents
            .acquire(render_id.clone(), Arc::from("<html><body>ok</body></html>"));
        let key = HtmlFrameKey {
            owner_id,
            instance_key: SharedString::from(instance_key.to_string()),
        };

        mgr.frames.insert(
            key.clone(),
            ManagedHtmlFrame {
                chat_id: ChatId::from(chat_id),
                owner_id,
                instance_key: SharedString::from(instance_key.to_string()),
                chat_view: WeakEntity::new_invalid(),
                request_gen: seq,
                phase: ManagedPhase::Ready(MockInstance { destroyed: false }),
                render_id: Some(render_id.clone()),
                registered_doc_id: Some(render_id),
                raw_html: Some(SharedString::new_static("<html><body>ok</body></html>")),
                height_px: HTML_RENDER_DEFAULT_HEIGHT,
                governor: HtmlRenderHeightGovernor::new(),
                pending_deferred_height: None,
                last_link_open_at: None,
                last_used_seq: seq,
                _load_task: None,
                _bridge_task: None,
                _height_defer_task: None,
            },
        );

        key
    }

    #[gpui::test]
    fn lazy_runtime_tab_teardown_grace_period_and_lru_eviction(cx: &mut TestAppContext) {
        reset_mock_counters();

        cx.update(|cx| {
            Theme::init(cx, WindowAppearance::Light);
            let owner_a = cx.new(|_| ()).entity_id();
            let owner_b = cx.new(|_| ()).entity_id();
            let mut mgr = HtmlWebViewManagerCore::<MockBackend>::new(Duration::from_secs(60), 2);

            // 1. Zero WebView runtime loaded before any preview opens.
            assert!(!mgr.is_runtime_alive());
            assert_eq!(mgr.active_count(), 0);
            assert_eq!(MOCK_INIT_CALLS.load(Ordering::SeqCst), 0);

            // Theme sync when 0 previews active must be a zero-cost no-op.
            mgr.sync_theme(cx);
            assert_eq!(MOCK_EVAL_CALLS.load(Ordering::SeqCst), 0);
            assert!(!mgr.is_runtime_alive());

            // 2. Manual preview lazily initializes runtime once.
            let id1 = "a".repeat(64);
            let id2 = "b".repeat(64);
            let id3 = "c".repeat(64);

            let bg = cx.background_executor().clone();
            let key1 =
                insert_mock_frame(&mut mgr, owner_a, "chat-a", "row-1-html", &id1, bg.clone());
            assert!(mgr.is_runtime_alive());
            assert_eq!(mgr.active_count(), 1);
            assert_eq!(mgr.documents.len(), 1);
            assert_eq!(MOCK_INIT_CALLS.load(Ordering::SeqCst), 1);
            let _key2 =
                insert_mock_frame(&mut mgr, owner_b, "chat-b", "row-2-html", &id2, bg.clone());
            assert_eq!(mgr.active_count(), 2);
            assert_eq!(MOCK_INIT_CALLS.load(Ordering::SeqCst), 1);

            // Theme sync pushes script to both live views.
            mgr.sync_theme(cx);
            assert_eq!(MOCK_EVAL_CALLS.load(Ordering::SeqCst), 2);

            // Reload invokes backend reload.
            mgr.reload_key(&key1, cx);
            assert_eq!(MOCK_RELOAD_CALLS.load(Ordering::SeqCst), 1);

            // 3. Opening a 3rd preview with max=2 evicts LRU (`key1`).
            let _key3 =
                insert_mock_frame(&mut mgr, owner_b, "chat-b", "row-3-html", &id3, bg.clone());
            assert_eq!(mgr.active_count(), 2);
            assert_eq!(MOCK_DESTROY_CALLS.load(Ordering::SeqCst), 1);
            assert!(
                mgr.peek(owner_a, &SharedString::new_static("row-1-html"))
                    .is_none()
            );

            // 4. Closing chat-b immediately destroys all of chat-b's views and releases docs,
            // while keeping the runtime warm until grace timer expires.
            assert!(mgr.release_matching(|entry| entry.chat_id == ChatId::from("chat-b")));
            assert_eq!(mgr.active_count(), 0);
            assert_eq!(mgr.documents.len(), 0);
            assert_eq!(MOCK_DESTROY_CALLS.load(Ordering::SeqCst), 3);
            assert!(mgr.is_runtime_alive());
            assert_eq!(MOCK_SHUTDOWN_CALLS.load(Ordering::SeqCst), 0);

            // Simulate grace timer arming.
            mgr.teardown_generation += 1;
            let gen_before_reopen = mgr.teardown_generation;

            // Re-opening a preview during grace window cancels teardown and reuses the runtime.
            let _key4 = insert_mock_frame(&mut mgr, owner_a, "chat-a", "row-4-html", &id1, bg);
            mgr.complete_idle_teardown(gen_before_reopen);
            assert!(mgr.is_runtime_alive());
            assert_eq!(MOCK_SHUTDOWN_CALLS.load(Ordering::SeqCst), 0);
            assert_eq!(MOCK_INIT_CALLS.load(Ordering::SeqCst), 1);

            // Closing last tab and letting grace period expire destroys the WebView runtime.
            assert!(mgr.release_matching(|entry| entry.chat_id == ChatId::from("chat-a")));
            assert_eq!(mgr.active_count(), 0);
            mgr.teardown_generation += 1;
            let final_gen = mgr.teardown_generation;
            mgr.complete_idle_teardown(final_gen);
            assert!(!mgr.is_runtime_alive());
            assert_eq!(MOCK_SHUTDOWN_CALLS.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn recognizes_html_markdown_fences_and_prepares_payloads() {
        assert!(is_html_language(Some(&SharedString::new_static("html"))));
        assert!(is_html_language(Some(&SharedString::new_static(" HTML "))));
        assert!(is_html_language(Some(&SharedString::new_static("htm"))));
        assert!(!is_html_language(Some(&SharedString::new_static("xml"))));
        assert!(!is_html_language(None));

        let prepared = prepare_html_payload_off_thread(
            &HtmlFrameSource::MarkdownCode {
                title: SharedString::new_static("HTML"),
                code: SharedString::new_static("<div>Hello</div>"),
                initial_height: MARKDOWN_HTML_INITIAL_HEIGHT,
            },
            None,
        )
        .expect("prepare markdown html");

        assert!(
            prepared
                .bootstrapped_html
                .contains(r#"<style id="nmd-theme">"#)
        );
        assert!(prepared.bootstrapped_html.contains("<div>Hello</div>"));
        assert_eq!(prepared.render_id.as_str().len(), 64);
    }

    #[test]
    fn pending_create_resolves_async_and_handles_dropped_sender() {
        let (tx_ok, rx_ok) = oneshot::channel::<Result<u32, WebViewCreateError>>();
        let (tx_drop, rx_drop) = oneshot::channel::<Result<u32, WebViewCreateError>>();
        tx_ok.send(Ok(42)).expect("send ok value");
        drop(tx_drop);

        let (ok, cancelled) = block_on(async move {
            let ok = PendingCreate::Pending(rx_ok).resolve().await;
            let cancelled = PendingCreate::Pending(rx_drop).resolve().await;
            (ok, cancelled)
        });
        assert_eq!(ok, Ok(42));
        assert!(matches!(cancelled, Err(WebViewCreateError::Failed(_))));
    }

    #[test]
    fn cleans_stale_webview2_temp_dirs_without_touching_current_pid_or_other_files() {
        let root = env::temp_dir().join(format!("nmd-html-temp-cleanup-test-{}", process::id()));

        let _ = fs::remove_dir_all(&root);

        // Cleaning a missing directory must be a no-op and must not create it.
        cleanup_stale_html_webview_temp_dirs(&root);
        assert!(!root.exists());

        fs::create_dir_all(&root).expect("create test temp dir");
        let stale = root.join("webview2-99999999-1");
        let stale_file = root.join("webview2-99999999-file");
        let current = root.join(format!("webview2-{}-1", process::id()));
        let unrelated_dir = root.join("other-cache");
        let unrelated_file = root.join("keep.txt");
        fs::create_dir_all(&stale).expect("create stale dir");
        fs::write(&stale_file, b"keep").expect("write stale-prefixed file");
        fs::create_dir_all(&current).expect("create current pid dir");
        fs::create_dir_all(&unrelated_dir).expect("create unrelated dir");
        fs::write(&unrelated_file, b"keep").expect("write unrelated file");
        cleanup_stale_html_webview_temp_dirs(&root);

        assert!(!stale.exists());
        assert!(stale_file.exists());
        assert!(current.exists());
        assert!(unrelated_dir.exists());
        assert!(unrelated_file.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prepares_webview_bridge_messages_and_gallery_digests_off_thread() {
        use serde_json::json;

        use crate::cache_util::ContentDigest;
        use crate::image_cache::ImageSourceRef;

        let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

        let raw_open_image = json!({
            "jsonrpc": "2.0",
            "method": "nmd/html-open-image",
            "params": {
                "src": png,
                "name": "Chart 1",
                "index": 1,
                "images": [
                    { "src": png, "name": "Chart 0" },
                    { "src": png, "name": "Chart 1" }
                ]
            }
        })
        .to_string();

        let Some(PreparedHtmlBridgeMessage::OpenImage { images, index }) =
            prepare_bridge_message_off_thread(&raw_open_image)
        else {
            panic!("expected prepared OpenImage message");
        };

        assert_eq!(index, 1);
        assert_eq!(images.len(), 2);
        assert_eq!(images[1].label.as_ref(), "Chart 1");
        assert_eq!(
            images[1].source,
            ImageSourceRef::DataUri {
                uri: SharedString::from(png),
                digest: ContentDigest::of_str(png),
            }
        );

        let raw_size = r#"{"jsonrpc":"2.0","method":"nmd/html-size","params":{"height":420}}"#;

        assert!(matches!(
            prepare_bridge_message_off_thread(raw_size),
            Some(PreparedHtmlBridgeMessage::SizeChanged { height })
                if (height - 420.0).abs() < f64::EPSILON
        ));
        assert!(prepare_bridge_message_off_thread("not json").is_none());
        assert!(
            prepare_bridge_message_off_thread(
                r#"{"jsonrpc":"2.0","method":"nmd/html-open-link","params":{"url":"javascript:alert(1)"}}"#
            )
            .is_none()
        );
    }
}
