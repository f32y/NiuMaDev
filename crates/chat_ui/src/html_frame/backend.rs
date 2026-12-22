//! Platform WebView backend abstraction and shared in-memory document registry.
//!
//! macOS uses `WKWebView` composited through `gpui::NativeView` (`macos.rs`), while platforms
//! without native compositor support yet fall back to `unsupported.rs`. Future OS backends
//! (such as Windows DirectComposition + WebView2 Visual Hosting) implement this trait without
//! altering the lifecycle manager or `ChatView` integration.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use futures::channel::mpsc;
use gpui::{App, Hsla, NativeView, SharedString, Window};
use nmd_base::id::HtmlRenderId;
use nmd_protocol::chat::HtmlBridgeMessage;
use rustc_hash::FxHashMap;

/// UI-thread content-addressed registry of prepared HTML documents served by custom URL scheme
/// handlers (`nmd-html://render/<sha256>`).
///
/// Both `HtmlWebViewManagerCore` and platform scheme handlers (`WKURLSchemeHandler` on macOS,
/// STA `WebResourceRequested` on Windows) run on the UI thread, so a lock-free `RefCell` avoids
/// unnecessary cross-thread locking while `Arc<str>` payloads allow zero-copy handoff from
/// background preparation threads.
#[derive(Default)]
pub(crate) struct HtmlDocumentRegistry {
    entries: RefCell<FxHashMap<HtmlRenderId, (usize, Arc<str>)>>,
}

impl HtmlDocumentRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn acquire(&self, render_id: HtmlRenderId, html: Arc<str>) {
        let mut entries = self.entries.borrow_mut();

        entries
            .entry(render_id)
            .and_modify(|(count, existing)| {
                *count += 1;
                *existing = Arc::clone(&html);
            })
            .or_insert((1, html));
    }

    pub(crate) fn release(&self, render_id: &HtmlRenderId) {
        let mut entries = self.entries.borrow_mut();

        if let Some((count, _)) = entries.get_mut(render_id) {
            if *count <= 1 {
                entries.remove(render_id);
            } else {
                *count -= 1;
            }
        }
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn get(&self, render_id: &HtmlRenderId) -> Option<Arc<str>> {
        self.entries
            .borrow()
            .get(render_id)
            .map(|(_, html)| Arc::clone(html))
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.borrow().len()
    }
}

/// Errors returned while preparing or creating a platform WebView instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WebViewCreateError {
    /// Platform does not support inline WebView compositing yet or the system runtime is absent.
    Unavailable(SharedString),
    /// Unexpected initialization or attachment failure.
    Failed(SharedString),
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) struct WebViewCreateParams {
    pub(crate) render_id: HtmlRenderId,
    pub(crate) initial_url: String,
    pub(crate) background: Hsla,
    pub(crate) allow_internal_scroll: bool,
    pub(crate) bridge_tx: mpsc::UnboundedSender<HtmlBridgeMessage>,
    pub(crate) documents: Rc<HtmlDocumentRegistry>,
}

/// One live embedded WebView bound to a single GPUI `Window`.
pub(crate) trait PlatformWebViewInstance {
    fn native_view(&self) -> Option<NativeView>;

    fn set_background(&self, color: Hsla, cx: &mut App);

    fn set_allow_internal_scroll(&self, allow: bool);

    fn eval_script(&self, script: &str);

    fn reload(&self, url: &str);

    /// Disconnects delegates/handlers and drops the underlying WebView resources immediately.
    fn destroy(&mut self);
}

/// Shared lazily-initialized platform WebView runtime (e.g. `WKProcessPool` on macOS,
/// `ICoreWebView2Environment` on Windows).
pub(crate) trait PlatformWebViewRuntime {
    type Instance: PlatformWebViewInstance;

    fn create_instance(
        &mut self,
        params: WebViewCreateParams,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Self::Instance, WebViewCreateError>;

    /// Destroys the shared WebView runtime/process pool once zero active previews remain after the
    /// configured idle grace window.
    fn shutdown(&mut self);
}

/// Platform WebView factory implemented per OS (or mocked in unit tests).
pub(crate) trait PlatformWebViewBackend: 'static {
    type Runtime: PlatformWebViewRuntime;

    /// Off-thread lazy preparation executed before the very first preview (e.g. `dlopen` of
    /// `WebKit.framework` on macOS or probing Evergreen WebView2 on Windows).
    fn prepare_off_thread() -> Result<(), WebViewCreateError>;

    /// Creates the shared runtime on the UI thread after `prepare_off_thread` succeeds.
    fn init_runtime() -> Result<Self::Runtime, WebViewCreateError>;
}
