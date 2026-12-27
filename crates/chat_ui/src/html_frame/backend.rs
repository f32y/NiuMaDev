//! Platform WebView backend abstraction and shared in-memory document registry.
//!
//! macOS uses `WKWebView` composited through `gpui::NativeView` (`macos.rs`), Windows uses
//! WebView2 Visual Hosting (`ICoreWebView2CompositionController`) over DirectComposition
//! (`windows.rs`), and other targets fall back to `unsupported.rs`.

use std::cell::RefCell;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;

use futures::channel::{mpsc, oneshot};
use gpui::{App, BackgroundExecutor, Hsla, NativeView, SharedString, Window};
use nmd_base::id::HtmlRenderId;
use nmd_html_render::parse_html_render_request_url;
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

/// Response payload resolved from [`HtmlDocumentRegistry`] without copying document bytes.
pub(crate) enum HtmlSchemeBody {
    Static(&'static [u8]),
    Owned(Arc<str>),
}

impl HtmlSchemeBody {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Static(bytes) => bytes,
            Self::Owned(text) => text.as_bytes(),
        }
    }
}

/// HTTP-like response metadata for custom `nmd-html://render/<sha256>` requests shared across
/// macOS `WKURLSchemeHandler` and Windows `WebResourceRequested`.
pub(crate) struct HtmlSchemeResponse {
    pub(crate) status_code: u16,
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub(crate) reason: &'static str,
    pub(crate) body: HtmlSchemeBody,
    pub(crate) include_csp: bool,
}

pub(crate) fn resolve_html_scheme_response(
    documents: &HtmlDocumentRegistry,
    url: &str,
    method: &str,
) -> HtmlSchemeResponse {
    if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
        return HtmlSchemeResponse {
            status_code: 405,
            reason: "Method Not Allowed",
            body: HtmlSchemeBody::Static(b"Method not allowed"),
            include_csp: false,
        };
    }

    match parse_html_render_request_url(url) {
        Ok(render_id) => match documents.get(&render_id) {
            Some(html) => {
                let body = if method.eq_ignore_ascii_case("HEAD") {
                    HtmlSchemeBody::Static(&[])
                } else {
                    HtmlSchemeBody::Owned(html)
                };

                HtmlSchemeResponse {
                    status_code: 200,
                    reason: "OK",
                    body,
                    include_csp: true,
                }
            }
            None => HtmlSchemeResponse {
                status_code: 404,
                reason: "Not Found",
                body: HtmlSchemeBody::Static(b"HTML render not found"),
                include_csp: false,
            },
        },
        Err(_) => HtmlSchemeResponse {
            status_code: 400,
            reason: "Bad Request",
            body: HtmlSchemeBody::Static(b"Invalid HTML render URL"),
            include_csp: false,
        },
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

/// Immediate or asynchronous completion handle for WebView runtime and instance creation.
///
/// Synchronous backends (`WKWebView`, unit-test mocks) return `Ready` with zero channel overhead,
/// while asynchronous COM backends (WebView2) return `Pending` and resolve on the UI STA thread
/// without blocking GPUI's `App` borrow.
pub(crate) enum PendingCreate<T> {
    Ready(Result<T, WebViewCreateError>),
    Pending(oneshot::Receiver<Result<T, WebViewCreateError>>),
    Mapped(Pin<Box<dyn Future<Output = Result<T, WebViewCreateError>>>>),
}

impl<T> PendingCreate<T> {
    pub(crate) async fn resolve(self) -> Result<T, WebViewCreateError> {
        match self {
            Self::Ready(res) => res,
            Self::Pending(rx) => rx.await.unwrap_or_else(|_| {
                Err(WebViewCreateError::Failed(SharedString::new_static(
                    "WebView initialization was cancelled before completing.",
                )))
            }),
            Self::Mapped(fut) => fut.await,
        }
    }

    pub(crate) fn map<U: 'static>(self, f: impl FnOnce(T) -> U + 'static) -> PendingCreate<U>
    where
        T: 'static,
    {
        match self {
            Self::Ready(res) => PendingCreate::Ready(res.map(f)),
            other => PendingCreate::Mapped(Box::pin(async move { other.resolve().await.map(f) })),
        }
    }
}

#[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
pub(crate) struct WebViewCreateParams {
    pub(crate) render_id: HtmlRenderId,
    pub(crate) initial_url: String,
    pub(crate) background: Hsla,
    pub(crate) allow_internal_scroll: bool,
    pub(crate) bridge_tx: mpsc::UnboundedSender<String>,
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

/// A newly created platform WebView awaiting attachment to its GPUI `Window`.
pub(crate) trait PlatformPendingWebViewInstance: Sized {
    type Instance: PlatformWebViewInstance;

    /// Attaches the created platform view to `window` on the UI thread.
    fn attach(
        self,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Self::Instance, WebViewCreateError>;

    /// Releases created platform resources when the preview request is cancelled before attach.
    fn cancel(self);
}

/// Shared lazily-initialized platform WebView runtime (e.g. `WKProcessPool` on macOS,
/// `ICoreWebView2Environment` on Windows).
pub(crate) trait PlatformWebViewRuntime {
    type Instance: PlatformWebViewInstance;

    type Pending: PlatformPendingWebViewInstance<Instance = Self::Instance>;

    fn begin_create_instance(
        &mut self,
        params: WebViewCreateParams,
        window: &mut Window,
        cx: &mut App,
    ) -> PendingCreate<Self::Pending>;

    /// Destroys the shared WebView runtime/process pool once zero active previews remain after the
    /// configured idle grace window.
    fn shutdown(&mut self);
}

/// Subdirectory prefix used under the app `Temp` directory for isolated WebView2 runtime profiles.
pub(crate) const WEBVIEW2_TEMP_DIR_PREFIX: &str = "webview2-";

/// Platform WebView factory implemented per OS (or mocked in unit tests).
pub(crate) trait PlatformWebViewBackend: 'static {
    type Runtime: PlatformWebViewRuntime;

    /// Off-thread lazy preparation executed before the very first preview (e.g. `dlopen` of
    /// `WebKit.framework` on macOS or probing Evergreen WebView2 and preparing `temp_dir` on
    /// Windows).
    fn prepare_off_thread(temp_dir: Option<&Path>) -> Result<(), WebViewCreateError>;

    /// Begins creating the shared runtime on the UI thread after `prepare_off_thread` succeeds.
    fn init_runtime(
        background_executor: BackgroundExecutor,
        temp_dir: Option<PathBuf>,
    ) -> PendingCreate<Self::Runtime>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_custom_scheme_responses_across_methods_and_status_codes() {
        let docs = HtmlDocumentRegistry::new();
        let hex_id = "a".repeat(64);
        let render_id = HtmlRenderId::from(hex_id.as_str());
        docs.acquire(render_id, Arc::from("<html>ok</html>"));
        let valid_url = format!("nmd-html://render/{hex_id}#nmd-theme=1");

        let ok_get = resolve_html_scheme_response(&docs, &valid_url, "GET");
        assert_eq!(ok_get.status_code, 200);
        assert_eq!(ok_get.reason, "OK");
        assert!(ok_get.include_csp);
        assert_eq!(ok_get.body.as_bytes(), b"<html>ok</html>");
        let ok_head = resolve_html_scheme_response(&docs, &valid_url, "HEAD");
        assert_eq!(ok_head.status_code, 200);
        assert!(ok_head.include_csp);
        assert!(ok_head.body.as_bytes().is_empty());

        let bad_method = resolve_html_scheme_response(&docs, &valid_url, "POST");
        assert_eq!(bad_method.status_code, 405);
        assert!(!bad_method.include_csp);
        let missing_url = format!("nmd-html://render/{}", "b".repeat(64));
        let not_found = resolve_html_scheme_response(&docs, &missing_url, "GET");
        assert_eq!(not_found.status_code, 404);
        assert!(!not_found.include_csp);
        let invalid = resolve_html_scheme_response(&docs, "nmd-html://other/bad", "GET");
        assert_eq!(invalid.status_code, 400);
        assert!(!invalid.include_csp);
    }
}
