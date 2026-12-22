//! Fallback backend for platforms whose GPUI renderer does not yet composite native WebViews.
//!
//! Windows requires DirectComposition `NativeView` compositing with WebView2 Visual Hosting
//! (`ICoreWebView2CompositionController`) before inline frames can render inside the transcript.

use gpui::{App, Hsla, NativeView, SharedString, Window};

use super::backend::{
    PlatformWebViewBackend, PlatformWebViewInstance, PlatformWebViewRuntime, WebViewCreateError,
    WebViewCreateParams,
};

pub(crate) struct UnsupportedWebViewBackend;

pub(crate) struct UnsupportedWebViewRuntime;

pub(crate) struct UnsupportedWebViewInstance;

impl PlatformWebViewBackend for UnsupportedWebViewBackend {
    type Runtime = UnsupportedWebViewRuntime;

    fn prepare_off_thread() -> Result<(), WebViewCreateError> {
        #[cfg(target_os = "windows")]
        let message =
            "Inline HTML preview on Windows requires GPUI DirectComposition + WebView2 support.";

        #[cfg(not(target_os = "windows"))]
        let message = "Inline HTML preview is currently supported on macOS only.";

        Err(WebViewCreateError::Unavailable(SharedString::new_static(
            message,
        )))
    }

    fn init_runtime() -> Result<Self::Runtime, WebViewCreateError> {
        Self::prepare_off_thread()?;

        Ok(UnsupportedWebViewRuntime)
    }
}

impl PlatformWebViewRuntime for UnsupportedWebViewRuntime {
    type Instance = UnsupportedWebViewInstance;

    fn create_instance(
        &mut self,
        _params: WebViewCreateParams,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Result<Self::Instance, WebViewCreateError> {
        Err(WebViewCreateError::Unavailable(SharedString::new_static(
            "Inline HTML preview is unavailable on this platform.",
        )))
    }

    fn shutdown(&mut self) {}
}

impl PlatformWebViewInstance for UnsupportedWebViewInstance {
    fn native_view(&self) -> Option<NativeView> {
        None
    }

    fn set_background(&self, _color: Hsla, _cx: &mut App) {}

    fn set_allow_internal_scroll(&self, _allow: bool) {}

    fn eval_script(&self, _script: &str) {}

    fn reload(&self, _url: &str) {}

    fn destroy(&mut self) {}
}
