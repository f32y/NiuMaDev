//! Platform embedded WebView backends (`WKWebView` on macOS, WebView2 on Windows, fallback elsewhere).

pub use self::backend::{
    HtmlDocumentRegistry, PendingCreate, PlatformPendingWebViewInstance, PlatformWebViewBackend,
    PlatformWebViewInstance, PlatformWebViewRuntime, WEBVIEW2_TEMP_DIR_PREFIX, WebViewCreateError,
    WebViewCreateParams,
};

mod backend;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod unsupported;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "macos")]
pub type ActiveWebViewBackend = macos::MacWebViewBackend;

#[cfg(target_os = "windows")]
pub type ActiveWebViewBackend = windows::WindowsWebViewBackend;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub type ActiveWebViewBackend = unsupported::UnsupportedWebViewBackend;
