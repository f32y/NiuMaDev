//! Sandboxed inline HTML preview cards, lazy platform WebView hosting, and idle process teardown.

pub use self::card::{
    HtmlPreviewAction, HtmlPreviewActionHandler, render_html_preview_body,
    render_tool_html_render_card, tool_html_render_toggle_key,
};
#[doc(hidden)]
pub use self::manager::configure_html_webview_mock_backend;
pub use self::manager::{
    DEFAULT_HTML_WEBVIEW_IDLE_GRACE, HtmlDocumentLoader, HtmlFramePhase, HtmlFrameSnapshot,
    HtmlFrameSource, HtmlThemeSnapshot, MARKDOWN_HTML_INITIAL_HEIGHT, MAX_ACTIVE_HTML_WEBVIEWS,
    NativeViewReserveHook, active_html_webview_count, cleanup_stale_html_webview_temp_dirs,
    close_html_preview, configure_html_webview_host, is_html_language,
    is_html_webview_runtime_alive, open_html_preview, peek_cached_html_height, peek_html_frame,
    release_chat_html_previews, release_owner_html_previews, reload_html_preview,
    sync_html_webview_theme,
};

mod backend;
mod card;
#[cfg(target_os = "macos")]
mod macos;
mod manager;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod unsupported;
#[cfg(target_os = "windows")]
mod windows;
