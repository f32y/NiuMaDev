//! Fallback backend for platforms without native WebView compositing.

use std::path::{Path, PathBuf};

use gpui::{App, BackgroundExecutor, Hsla, NativeView, SharedString, Window};

use crate::html_frame::backend::{
    PendingCreate, PlatformPendingWebViewInstance, PlatformWebViewBackend, PlatformWebViewInstance,
    PlatformWebViewRuntime, WebViewCreateError, WebViewCreateParams,
};

pub(crate) struct UnsupportedWebViewBackend;

pub(crate) struct UnsupportedWebViewRuntime;

pub(crate) struct UnsupportedPendingInstance;

pub(crate) struct UnsupportedWebViewInstance;

impl PlatformWebViewBackend for UnsupportedWebViewBackend {
    type Runtime = UnsupportedWebViewRuntime;

    fn prepare_off_thread(_temp_dir: Option<&Path>) -> Result<(), WebViewCreateError> {
        let message = "Inline HTML preview is currently supported on macOS and Windows only.";
        Err(WebViewCreateError::Unavailable(SharedString::new_static(
            message,
        )))
    }

    fn init_runtime(
        _background_executor: BackgroundExecutor,
        _temp_dir: Option<PathBuf>,
    ) -> PendingCreate<Self::Runtime> {
        PendingCreate::Ready(Self::prepare_off_thread(None).map(|()| UnsupportedWebViewRuntime))
    }
}

impl PlatformPendingWebViewInstance for UnsupportedPendingInstance {
    type Instance = UnsupportedWebViewInstance;

    fn attach(
        self,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Result<Self::Instance, WebViewCreateError> {
        Err(WebViewCreateError::Unavailable(SharedString::new_static(
            "Inline HTML preview is unavailable on this platform.",
        )))
    }

    fn cancel(self) {}
}

impl PlatformWebViewRuntime for UnsupportedWebViewRuntime {
    type Instance = UnsupportedWebViewInstance;

    type Pending = UnsupportedPendingInstance;

    fn begin_create_instance(
        &mut self,
        _params: WebViewCreateParams,
        _window: &mut Window,
        _cx: &mut App,
    ) -> PendingCreate<Self::Pending> {
        PendingCreate::Ready(Err(WebViewCreateError::Unavailable(
            SharedString::new_static("Inline HTML preview is unavailable on this platform."),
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
