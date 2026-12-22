//! Lazy-loaded Windows WebView2 Visual Hosting backend composited via GPUI DirectComposition.
//!
//! `EmbeddedBrowserWebView.dll` is loaded on demand by `WebView2LoaderStatic.lib` only after
//! the user clicks Preview on an HTML frame. Cold app startup and default transcript rendering
//! perform zero WebView2 or COM runtime initialization.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use std::{fs, mem, process};

use futures::channel::oneshot;
use gpui::{
    App, BackgroundExecutor, Bounds, DevicePixels, Hsla, NativeView, Rgba, SharedString, Window,
    WindowsNativeViewBridge, WindowsNativeViewHost,
};
use nmd_protocol::chat::{
    HTML_RENDER_RESPONSE_HEADERS, HTML_RENDER_SCHEME, is_allowed_html_frame_navigation,
    parse_html_bridge_message,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_BOUNDS_MODE_USE_RAW_PIXELS, COREWEBVIEW2_COLOR, COREWEBVIEW2_KEY_EVENT_KIND,
    COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN, COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN,
    COREWEBVIEW2_MOUSE_EVENT_KIND, COREWEBVIEW2_MOUSE_EVENT_KIND_HORIZONTAL_WHEEL,
    COREWEBVIEW2_MOUSE_EVENT_KIND_LEAVE, COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOUBLE_CLICK,
    COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOWN, COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_UP,
    COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_DOUBLE_CLICK,
    COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_DOWN,
    COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_UP, COREWEBVIEW2_MOUSE_EVENT_KIND_MOVE,
    COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_DOUBLE_CLICK,
    COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_DOWN, COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_UP,
    COREWEBVIEW2_MOUSE_EVENT_KIND_WHEEL, COREWEBVIEW2_MOUSE_EVENT_KIND_X_BUTTON_DOUBLE_CLICK,
    COREWEBVIEW2_MOUSE_EVENT_KIND_X_BUTTON_DOWN, COREWEBVIEW2_MOUSE_EVENT_KIND_X_BUTTON_UP,
    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS, COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_CONTROL,
    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_LEFT_BUTTON,
    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_MIDDLE_BUTTON,
    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_NONE, COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_RIGHT_BUTTON,
    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_SHIFT, COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_X_BUTTON1,
    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_X_BUTTON2, COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL, CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2,
    ICoreWebView2CompositionController, ICoreWebView2Controller, ICoreWebView2Controller2,
    ICoreWebView2Controller3, ICoreWebView2Controller4, ICoreWebView2Environment,
    ICoreWebView2Environment3, ICoreWebView2EnvironmentOptions,
    ICoreWebView2WebResourceRequestedEventArgs,
};
use webview2_com::{
    AcceleratorKeyPressedEventHandler, CoreWebView2CustomSchemeRegistration,
    CoreWebView2EnvironmentOptions, CreateCoreWebView2CompositionControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, CursorChangedEventHandler,
    FocusChangedEventHandler, NavigationStartingEventHandler, NewWindowRequestedEventHandler,
    WebMessageReceivedEventHandler, WebResourceRequestedEventHandler, take_pwstr,
};
use windows_062::Win32::Foundation::{ERROR_SUCCESS, HWND, POINT, RECT};
use windows_062::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW,
};
use windows_062::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_062::Win32::UI::Shell::SHCreateMemStream;
use windows_062::Win32::UI::WindowsAndMessaging::{
    HCURSOR, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDBLCLK, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDBLCLK, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_XBUTTONDBLCLK, WM_XBUTTONDOWN, WM_XBUTTONUP,
};
use windows_core_062::{HSTRING, IUnknown, Interface, PCWSTR, PWSTR, w};

use super::backend::{
    HtmlDocumentRegistry, PendingCreate, PlatformPendingWebViewInstance, PlatformWebViewBackend,
    PlatformWebViewInstance, PlatformWebViewRuntime, WEBVIEW2_TEMP_DIR_PREFIX, WebViewCreateError,
    WebViewCreateParams, resolve_html_scheme_response,
};
use crate::cache_util::rgba_bytes;

const WEBVIEW2_MISSING_MESSAGE: &str =
    "Microsoft Edge WebView2 Runtime is not installed on this Windows system.";

const WEBVIEW2_TEMP_DIR_MISSING_MESSAGE: &str =
    "HTML WebView temporary directory is not configured.";

const WEBVIEW2_REG_PATHS: [(HKEY, PCWSTR); 3] = [
    (
        HKEY_LOCAL_MACHINE,
        w!(
            r"SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"
        ),
    ),
    (
        HKEY_LOCAL_MACHINE,
        w!(r"SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"),
    ),
    (
        HKEY_CURRENT_USER,
        w!(r"Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"),
    ),
];

const MK_LBUTTON_MASK: usize = 0x0001;
const MK_RBUTTON_MASK: usize = 0x0002;
const MK_SHIFT_MASK: usize = 0x0004;
const MK_CONTROL_MASK: usize = 0x0008;
const MK_MBUTTON_MASK: usize = 0x0010;
const MK_XBUTTON1_MASK: usize = 0x0020;
const MK_XBUTTON2_MASK: usize = 0x0040;

static WEBVIEW2_RUNTIME_DETECTED: AtomicBool = AtomicBool::new(false);
static NEXT_USER_DATA_GEN: AtomicU64 = AtomicU64::new(1);

pub(crate) struct WindowsWebViewBackend;

impl PlatformWebViewBackend for WindowsWebViewBackend {
    type Runtime = WindowsWebViewRuntime;

    fn prepare_off_thread(temp_dir: Option<&Path>) -> Result<(), WebViewCreateError> {
        let Some(dir) = temp_dir else {
            return Err(WebViewCreateError::Failed(SharedString::new_static(
                WEBVIEW2_TEMP_DIR_MISSING_MESSAGE,
            )));
        };

        if !WEBVIEW2_RUNTIME_DETECTED.load(Ordering::Acquire) {
            if !detect_evergreen_webview2_runtime() {
                return Err(WebViewCreateError::Unavailable(SharedString::new_static(
                    WEBVIEW2_MISSING_MESSAGE,
                )));
            }

            WEBVIEW2_RUNTIME_DETECTED.store(true, Ordering::Release);
        }

        if let Err(err) = fs::create_dir_all(dir) {
            return Err(WebViewCreateError::Failed(SharedString::from(format!(
                "Failed to prepare WebView2 temporary directory: {err}"
            ))));
        }

        Ok(())
    }

    fn init_runtime(
        background_executor: BackgroundExecutor,
        temp_dir: Option<PathBuf>,
    ) -> PendingCreate<Self::Runtime> {
        let generation = NEXT_USER_DATA_GEN.fetch_add(1, Ordering::Relaxed);

        let user_data_dir = match resolve_user_data_dir(temp_dir.as_deref(), generation) {
            Ok(dir) => dir,
            Err(err) => return PendingCreate::Ready(Err(err)),
        };

        let options = build_environment_options();
        let user_data_hstring = HSTRING::from(user_data_dir.as_os_str());
        let (tx, rx) = oneshot::channel();
        let dir_for_callback = user_data_dir.clone();
        let bg_for_callback = background_executor.clone();

        let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
            move |error_code, environment| {
                let outcome = match (error_code, environment) {
                    (Ok(()), Some(environment)) => Ok(WindowsWebViewRuntime {
                        environment: Some(environment),
                        user_data_dir: Some(dir_for_callback),
                        background_executor: bg_for_callback,
                    }),
                    (Err(err), _) => Err(WebViewCreateError::Failed(SharedString::from(format!(
                        "Failed to create WebView2 environment: {err}"
                    )))),
                    (Ok(()), None) => Err(WebViewCreateError::Failed(SharedString::new_static(
                        "WebView2 environment creation returned no environment handle.",
                    ))),
                };

                if let Err(Ok(mut runtime)) = tx.send(outcome) {
                    runtime.shutdown();
                }

                Ok(())
            },
        ));

        // SAFETY: Called on GPUI's UI STA thread with a valid options COM object and
        // stack-pinned HSTRING user data folder path.
        let start_result = unsafe {
            CreateCoreWebView2EnvironmentWithOptions(
                PCWSTR::null(),
                PCWSTR(user_data_hstring.as_ptr()),
                &options,
                &handler,
            )
        };

        if let Err(err) = start_result {
            schedule_user_data_cleanup(background_executor, user_data_dir);

            return PendingCreate::Ready(Err(WebViewCreateError::Failed(SharedString::from(
                format!("Failed to start WebView2 runtime: {err}"),
            ))));
        }

        PendingCreate::Pending(rx)
    }
}

pub(crate) struct WindowsWebViewRuntime {
    environment: Option<ICoreWebView2Environment>,
    user_data_dir: Option<PathBuf>,
    background_executor: BackgroundExecutor,
}

impl PlatformWebViewRuntime for WindowsWebViewRuntime {
    type Instance = WindowsWebViewInstance;

    type Pending = WindowsPendingWebViewInstance;

    fn begin_create_instance(
        &mut self,
        params: WebViewCreateParams,
        window: &mut Window,
        _cx: &mut App,
    ) -> PendingCreate<Self::Pending> {
        let parent_hwnd = match extract_window_hwnd(window) {
            Ok(hwnd) => hwnd,
            Err(err) => return PendingCreate::Ready(Err(err)),
        };

        let Some(environment) = self.environment.clone() else {
            return PendingCreate::Ready(Err(WebViewCreateError::Failed(
                SharedString::new_static("WebView2 environment is not initialized."),
            )));
        };

        let env3: ICoreWebView2Environment3 = match environment.cast() {
            Ok(env3) => env3,
            Err(err) => {
                return PendingCreate::Ready(Err(WebViewCreateError::Unavailable(
                    SharedString::from(format!(
                        "Installed WebView2 runtime does not support Visual Hosting: {err}"
                    )),
                )));
            }
        };

        let (tx, rx) = oneshot::channel();

        let handler = CreateCoreWebView2CompositionControllerCompletedHandler::create(Box::new(
            move |error_code, composition| {
                let outcome = match (error_code, composition) {
                    (Ok(()), Some(composition)) => {
                        configure_composition_controller(&environment, composition, params)
                    }
                    (Err(err), _) => Err(WebViewCreateError::Failed(SharedString::from(format!(
                        "Failed to create WebView2 composition controller: {err}"
                    )))),
                    (Ok(()), None) => Err(WebViewCreateError::Failed(SharedString::new_static(
                        "WebView2 composition controller creation returned no controller.",
                    ))),
                };

                if let Err(Ok(pending)) = tx.send(outcome) {
                    pending.cancel();
                }

                Ok(())
            },
        ));

        // SAFETY: `parent_hwnd` is the live Win32 HWND owned by `window` on the UI STA thread.
        if let Err(err) =
            unsafe { env3.CreateCoreWebView2CompositionController(parent_hwnd, &handler) }
        {
            return PendingCreate::Ready(Err(WebViewCreateError::Failed(SharedString::from(
                format!("Failed to start WebView2 composition controller: {err}"),
            ))));
        }

        PendingCreate::Pending(rx)
    }

    fn shutdown(&mut self) {
        self.environment = None;

        if let Some(dir) = self.user_data_dir.take() {
            schedule_user_data_cleanup(self.background_executor.clone(), dir);
        }
    }
}

impl Drop for WindowsWebViewRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct EventTokens {
    web_resource_requested: Option<i64>,
    navigation_starting: Option<i64>,
    new_window_requested: Option<i64>,
    web_message_received: Option<i64>,
    cursor_changed: Option<i64>,
    got_focus: Option<i64>,
    accelerator_key_pressed: Option<i64>,
}

struct WebView2HostState {
    composition: ICoreWebView2CompositionController,
    controller: ICoreWebView2Controller,
    controller2: Option<ICoreWebView2Controller2>,
    controller3: Option<ICoreWebView2Controller3>,
    bridge: RefCell<Option<WindowsNativeViewBridge>>,
    allow_internal_scroll: Cell<bool>,
    last_bg_color: Cell<Option<[u8; 4]>>,
    last_size_px: Cell<Option<(i32, i32)>>,
    last_scale_factor: Cell<Option<f32>>,
    visible: Cell<bool>,
    closed: Cell<bool>,
}

struct WebView2Host {
    state: Rc<WebView2HostState>,
}

impl WindowsNativeViewHost for WebView2Host {
    fn set_bridge(&self, bridge: WindowsNativeViewBridge) {
        *self.state.bridge.borrow_mut() = Some(bridge);
    }

    fn set_visual_target(&self, visual: NonNull<c_void>) {
        if self.state.closed.get() {
            return;
        }

        let raw = visual.as_ptr();

        // SAFETY: `visual` is a valid `IDCompositionVisual` COM pointer borrowed for this call.
        // `SetRootVisualTarget` AddRefs the visual internally without taking our reference.
        unsafe {
            if let Some(target) = IUnknown::from_raw_borrowed(&raw) {
                let _ = self.state.composition.SetRootVisualTarget(target);
            }
        }
    }

    fn set_layout(&self, bounds_px: Bounds<DevicePixels>, visible: bool, scale_factor: f32) {
        if self.state.closed.get() {
            return;
        }

        let width = bounds_px.size.width.0.max(0);
        let height = bounds_px.size.height.0.max(0);

        if width > 0 && height > 0 && self.state.last_size_px.get() != Some((width, height)) {
            self.state.last_size_px.set(Some((width, height)));

            let rect = RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            };

            // SAFETY: UI STA thread against a live controller.
            unsafe {
                let _ = self.state.controller.SetBounds(rect);
            }
        }

        if scale_factor > 0.0
            && self
                .state
                .last_scale_factor
                .get()
                .is_none_or(|prev| (prev - scale_factor).abs() > f32::EPSILON)
        {
            self.state.last_scale_factor.set(Some(scale_factor));

            if let Some(controller3) = &self.state.controller3 {
                // SAFETY: UI STA thread against a live controller3.
                unsafe {
                    let _ = controller3.SetRasterizationScale(f64::from(scale_factor));
                }
            }
        }

        if self.state.visible.get() != visible {
            self.state.visible.set(visible);

            // SAFETY: UI STA thread against a live controller.
            unsafe {
                let _ = self.state.controller.SetIsVisible(visible);
            }
        }
    }

    fn on_window_moved(&self) {
        if self.state.closed.get() {
            return;
        }

        // SAFETY: UI STA thread against a live controller.
        unsafe {
            let _ = self.state.controller.NotifyParentWindowPositionChanged();
        }
    }

    fn set_focused(&self, focused: bool) {
        if self.state.closed.get() || !focused {
            return;
        }

        // SAFETY: UI STA thread against a live controller.
        unsafe {
            let _ = self
                .state
                .controller
                .MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        }
    }

    fn on_mouse_message(&self, msg: u32, wparam: usize, x_px: i32, y_px: i32) {
        if self.state.closed.get() {
            return;
        }

        let Some(kind) = win32_mouse_event_kind(msg) else {
            return;
        };

        let (virtual_keys, mouse_data, point) = if msg == WM_MOUSELEAVE {
            (
                COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_NONE,
                0,
                POINT { x: 0, y: 0 },
            )
        } else {
            let data = match msg {
                WM_XBUTTONDOWN | WM_XBUTTONUP | WM_XBUTTONDBLCLK => {
                    ((wparam >> 16) & 0xFFFF) as u32
                }
                _ => 0,
            };

            (win32_virtual_keys(wparam), data, POINT { x: x_px, y: y_px })
        };

        // SAFETY: UI STA thread against a live composition controller.
        unsafe {
            let _ = self
                .state
                .composition
                .SendMouseInput(kind, virtual_keys, mouse_data, point);
        }
    }

    fn on_mouse_wheel(&self, msg: u32, wparam: usize, x_px: i32, y_px: i32) -> bool {
        if self.state.closed.get() || !self.state.allow_internal_scroll.get() {
            return false;
        }

        let kind = match msg {
            WM_MOUSEWHEEL => COREWEBVIEW2_MOUSE_EVENT_KIND_WHEEL,
            WM_MOUSEHWHEEL => COREWEBVIEW2_MOUSE_EVENT_KIND_HORIZONTAL_WHEEL,
            _ => return false,
        };

        let wheel_delta = ((wparam >> 16) & 0xFFFF) as u32;
        let virtual_keys = win32_virtual_keys(wparam);
        let point = POINT { x: x_px, y: y_px };

        // SAFETY: UI STA thread against a live composition controller.
        unsafe {
            let _ = self
                .state
                .composition
                .SendMouseInput(kind, virtual_keys, wheel_delta, point);
        }

        true
    }

    fn cursor(&self) -> Option<NonNull<c_void>> {
        if self.state.closed.get() {
            return None;
        }

        let mut hcursor = HCURSOR::default();

        // SAFETY: UI STA thread against a live composition controller.
        if unsafe { self.state.composition.Cursor(&mut hcursor) }.is_ok() {
            NonNull::new(hcursor.0)
        } else {
            None
        }
    }
}

pub(crate) struct WindowsPendingWebViewInstance {
    webview: ICoreWebView2,
    host_state: Rc<WebView2HostState>,
    initial_load_pending: Rc<Cell<bool>>,
    tokens: EventTokens,
    initial_url: String,
    background: Hsla,
}

impl PlatformPendingWebViewInstance for WindowsPendingWebViewInstance {
    type Instance = WindowsWebViewInstance;

    fn attach(
        self,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Self::Instance, WebViewCreateError> {
        let host = WebView2Host {
            state: Rc::clone(&self.host_state),
        };

        let native_view = match NativeView::new_windows(Box::new(host), window, cx) {
            Ok(nv) => nv,
            Err(err) => {
                self.cancel();

                return Err(WebViewCreateError::Failed(SharedString::from(
                    err.to_string(),
                )));
            }
        };

        native_view.set_background(self.background, cx);

        let url_hstring = HSTRING::from(self.initial_url.as_str());

        // SAFETY: Navigate after `NativeView::new_windows` attaches the DirectComposition visual
        // so the initial paint renders directly into the live composition target.
        unsafe {
            let _ = self.webview.Navigate(&url_hstring);
        }

        Ok(WindowsWebViewInstance {
            native_view: Some(native_view),
            webview: Some(self.webview),
            host_state: self.host_state,
            initial_load_pending: self.initial_load_pending,
            tokens: self.tokens,
        })
    }

    fn cancel(mut self) {
        teardown_webview2_resources(Some(&self.webview), &self.host_state, &mut self.tokens);
    }
}

pub(crate) struct WindowsWebViewInstance {
    native_view: Option<NativeView>,
    webview: Option<ICoreWebView2>,
    host_state: Rc<WebView2HostState>,
    initial_load_pending: Rc<Cell<bool>>,
    tokens: EventTokens,
}

impl PlatformWebViewInstance for WindowsWebViewInstance {
    fn native_view(&self) -> Option<NativeView> {
        self.native_view.clone()
    }

    fn set_background(&self, color: Hsla, cx: &mut App) {
        if let Some(native_view) = &self.native_view {
            native_view.set_background(color, cx);
        }

        if self.host_state.closed.get() {
            return;
        }

        let next_rgba = rgba_bytes(Rgba::from(color));

        if self.host_state.last_bg_color.get() == Some(next_rgba) {
            return;
        }

        self.host_state.last_bg_color.set(Some(next_rgba));

        if let Some(controller2) = &self.host_state.controller2 {
            // SAFETY: UI STA thread against a live controller2.
            unsafe {
                let _ =
                    controller2.SetDefaultBackgroundColor(rgba_bytes_to_webview2_color(next_rgba));
            }
        }
    }

    fn set_allow_internal_scroll(&self, allow: bool) {
        self.host_state.allow_internal_scroll.set(allow);
    }

    fn eval_script(&self, script: &str) {
        if self.host_state.closed.get() {
            return;
        }

        if let Some(webview) = &self.webview {
            let script_hstring = HSTRING::from(script);

            // SAFETY: UI STA thread against a live ICoreWebView2.
            unsafe {
                let _ = webview.ExecuteScript(&script_hstring, None);
            }
        }
    }

    fn reload(&self, url: &str) {
        if self.host_state.closed.get() {
            return;
        }

        self.initial_load_pending.set(true);

        let Some(webview) = &self.webview else {
            return;
        };

        let mut source_pwstr = PWSTR::null();

        let current_url = if unsafe { webview.Source(&mut source_pwstr) }.is_ok() {
            Some(take_pwstr(source_pwstr))
        } else {
            None
        };

        // SAFETY: UI STA thread against a live ICoreWebView2. Avoid issuing `Navigate` and
        // `Reload` back-to-back because the second async request can cancel the first.
        unsafe {
            match current_url.as_deref() {
                Some(current) if current == url => {
                    let _ = webview.Reload();
                }
                Some(current) if strip_url_fragment(current) == strip_url_fragment(url) => {
                    if let Ok(url_json) = serde_json::to_string(url) {
                        let script = format!(
                            "try{{history.replaceState(null,'',{url_json});}}catch(_){{}}location.reload();"
                        );

                        let script_hstring = HSTRING::from(script.as_str());

                        let _ = webview.ExecuteScript(&script_hstring, None);
                    } else {
                        let _ = webview.Reload();
                    }
                }
                _ => {
                    let url_hstring = HSTRING::from(url);

                    let _ = webview.Navigate(&url_hstring);
                }
            }
        }
    }

    fn destroy(&mut self) {
        let webview = self.webview.take();

        teardown_webview2_resources(webview.as_ref(), &self.host_state, &mut self.tokens);

        self.native_view = None;
    }
}

impl Drop for WindowsWebViewInstance {
    fn drop(&mut self) {
        self.destroy();
    }
}

fn teardown_webview2_resources(
    webview: Option<&ICoreWebView2>,
    host_state: &WebView2HostState,
    tokens: &mut EventTokens,
) {
    if host_state.closed.replace(true) {
        return;
    }

    *host_state.bridge.borrow_mut() = None;

    // SAFETY: Runs on GPUI's UI STA thread before closing the WebView2 controller.
    unsafe {
        if let Some(webview) = webview {
            if let Some(token) = tokens.web_resource_requested.take() {
                let _ = webview.remove_WebResourceRequested(token);
            }

            if let Some(token) = tokens.navigation_starting.take() {
                let _ = webview.remove_NavigationStarting(token);
            }

            if let Some(token) = tokens.new_window_requested.take() {
                let _ = webview.remove_NewWindowRequested(token);
            }

            if let Some(token) = tokens.web_message_received.take() {
                let _ = webview.remove_WebMessageReceived(token);
            }
        }

        if let Some(token) = tokens.cursor_changed.take() {
            let _ = host_state.composition.remove_CursorChanged(token);
        }

        if let Some(token) = tokens.got_focus.take() {
            let _ = host_state.controller.remove_GotFocus(token);
        }

        if let Some(token) = tokens.accelerator_key_pressed.take() {
            let _ = host_state.controller.remove_AcceleratorKeyPressed(token);
        }

        let _ = host_state.composition.SetRootVisualTarget(None);
        let _ = host_state.controller.Close();
    }
}

fn configure_composition_controller(
    environment: &ICoreWebView2Environment,
    composition: ICoreWebView2CompositionController,
    params: WebViewCreateParams,
) -> Result<WindowsPendingWebViewInstance, WebViewCreateError> {
    let controller: ICoreWebView2Controller = composition.cast().map_err(|err| {
        WebViewCreateError::Failed(SharedString::from(format!(
            "Failed to query ICoreWebView2Controller: {err}"
        )))
    })?;

    let controller2: Option<ICoreWebView2Controller2> = controller.cast().ok();
    let controller3: Option<ICoreWebView2Controller3> = controller.cast().ok();
    let controller4: Option<ICoreWebView2Controller4> = controller.cast().ok();

    let webview = unsafe { controller.CoreWebView2() }.map_err(|err| {
        WebViewCreateError::Failed(SharedString::from(format!(
            "Failed to acquire ICoreWebView2: {err}"
        )))
    })?;

    let initial_bg_rgba = rgba_bytes(Rgba::from(params.background));

    // SAFETY: Configure sandbox settings, raw-pixel layout mode, and opaque theme backing color.
    unsafe {
        if let Ok(settings) = webview.Settings() {
            let _ = settings.SetIsScriptEnabled(true);
            let _ = settings.SetIsWebMessageEnabled(true);
            let _ = settings.SetAreDefaultScriptDialogsEnabled(false);
            let _ = settings.SetIsStatusBarEnabled(false);
            let _ = settings.SetAreDevToolsEnabled(false);
            let _ = settings.SetAreDefaultContextMenusEnabled(false);
            let _ = settings.SetAreHostObjectsAllowed(false);
            let _ = settings.SetIsZoomControlEnabled(false);
            let _ = settings.SetIsBuiltInErrorPageEnabled(false);
        }

        if let Some(c2) = &controller2 {
            let _ = c2.SetDefaultBackgroundColor(rgba_bytes_to_webview2_color(initial_bg_rgba));
        }

        if let Some(c3) = &controller3 {
            let _ = c3.SetBoundsMode(COREWEBVIEW2_BOUNDS_MODE_USE_RAW_PIXELS);
            let _ = c3.SetShouldDetectMonitorScaleChanges(false);
        }

        if let Some(c4) = &controller4 {
            let _ = c4.SetAllowExternalDrop(false);
        }

        let _ = controller.SetIsVisible(false);
    }

    let host_state = Rc::new(WebView2HostState {
        composition: composition.clone(),
        controller: controller.clone(),
        controller2,
        controller3,
        bridge: RefCell::new(None),
        allow_internal_scroll: Cell::new(params.allow_internal_scroll),
        last_bg_color: Cell::new(Some(initial_bg_rgba)),
        last_size_px: Cell::new(None),
        last_scale_factor: Cell::new(None),
        visible: Cell::new(false),
        closed: Cell::new(false),
    });

    let initial_load_pending = Rc::new(Cell::new(true));

    let mut tokens = EventTokens {
        web_resource_requested: None,
        navigation_starting: None,
        new_window_requested: None,
        web_message_received: None,
        cursor_changed: None,
        got_focus: None,
        accelerator_key_pressed: None,
    };

    // 1. Custom URL scheme resource serving (`nmd-html://render/<sha256>`).
    let scheme_filter = HSTRING::from(format!("{HTML_RENDER_SCHEME}://*"));
    let docs = Rc::clone(&params.documents);
    let env_for_resources = environment.clone();

    let resource_handler = WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            serve_custom_scheme_request(&env_for_resources, &docs, &args);
        }

        Ok(())
    }));

    unsafe {
        let _ = webview
            .AddWebResourceRequestedFilter(&scheme_filter, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL);

        let mut token = 0i64;

        if webview
            .add_WebResourceRequested(&resource_handler, &mut token)
            .is_ok()
        {
            tokens.web_resource_requested = Some(token);
        }
    }

    // 2. Top-level navigation sandbox guard.
    let expected_render_id = params.render_id.clone();
    let pending_flag = Rc::clone(&initial_load_pending);

    let nav_handler = NavigationStartingEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            let mut uri_pwstr = PWSTR::null();

            let allow = if unsafe { args.Uri(&mut uri_pwstr) }.is_ok() {
                let uri = take_pwstr(uri_pwstr);
                let is_initial = pending_flag.get();

                if is_allowed_html_frame_navigation(&expected_render_id, &uri, is_initial) {
                    if is_initial {
                        pending_flag.set(false);
                    }

                    true
                } else {
                    false
                }
            } else {
                false
            };

            if !allow {
                unsafe {
                    let _ = args.SetCancel(true);
                }
            }
        }

        Ok(())
    }));

    unsafe {
        let mut token = 0i64;

        if webview
            .add_NavigationStarting(&nav_handler, &mut token)
            .is_ok()
        {
            tokens.navigation_starting = Some(token);
        }
    }

    // 3. Block popups / target=_blank new windows.
    let popup_handler = NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            unsafe {
                let _ = args.SetHandled(true);
            }
        }

        Ok(())
    }));

    unsafe {
        let mut token = 0i64;

        if webview
            .add_NewWindowRequested(&popup_handler, &mut token)
            .is_ok()
        {
            tokens.new_window_requested = Some(token);
        }
    }

    // 4. JS -> host bridge (`window.chrome.webview.postMessage`).
    let bridge_tx = params.bridge_tx;

    let msg_handler = WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            let mut msg_pwstr = PWSTR::null();

            let raw_text = if unsafe { args.TryGetWebMessageAsString(&mut msg_pwstr) }.is_ok() {
                Some(take_pwstr(msg_pwstr))
            } else {
                let mut json_pwstr = PWSTR::null();

                if unsafe { args.WebMessageAsJson(&mut json_pwstr) }.is_ok() {
                    Some(take_pwstr(json_pwstr))
                } else {
                    None
                }
            };

            if let Some(raw_text) = raw_text
                && let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw_text)
                && let Some(parsed) = parse_html_bridge_message(&value)
            {
                let _ = bridge_tx.unbounded_send(parsed);
            }
        }

        Ok(())
    }));

    unsafe {
        let mut token = 0i64;

        if webview
            .add_WebMessageReceived(&msg_handler, &mut token)
            .is_ok()
        {
            tokens.web_message_received = Some(token);
        }
    }

    // 5. Cursor updates from WebView2 -> GPUI window.
    let state_for_cursor = Rc::clone(&host_state);

    let cursor_handler = CursorChangedEventHandler::create(Box::new(move |_, _| {
        if !state_for_cursor.closed.get()
            && let Some(bridge) = state_for_cursor.bridge.borrow().clone()
        {
            bridge.invalidate_cursor();
        }

        Ok(())
    }));

    unsafe {
        let mut token = 0i64;

        if composition
            .add_CursorChanged(&cursor_handler, &mut token)
            .is_ok()
        {
            tokens.cursor_changed = Some(token);
        }
    }

    // 6. Focus notifications from WebView2 -> GPUI FocusHandle.
    let state_for_focus = Rc::clone(&host_state);

    let focus_handler = FocusChangedEventHandler::create(Box::new(move |_, _| {
        if !state_for_focus.closed.get()
            && let Some(bridge) = state_for_focus.bridge.borrow().clone()
        {
            bridge.notify_focused();
        }

        Ok(())
    }));

    unsafe {
        let mut token = 0i64;

        if controller.add_GotFocus(&focus_handler, &mut token).is_ok() {
            tokens.got_focus = Some(token);
        }
    }

    // 7. Reserved host shortcuts ahead of WebView2 keyboard handling.
    let state_for_keys = Rc::clone(&host_state);

    let key_handler = AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
        if state_for_keys.closed.get() {
            return Ok(());
        }

        let Some(args) = args else {
            return Ok(());
        };

        let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();

        if unsafe { args.KeyEventKind(&mut kind) }.is_err()
            || (kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                && kind != COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN)
        {
            return Ok(());
        }

        let mut virtual_key = 0u32;
        let mut lparam = 0i32;

        if unsafe { args.VirtualKey(&mut virtual_key) }.is_err()
            || unsafe { args.KeyEventLParam(&mut lparam) }.is_err()
        {
            return Ok(());
        }

        if let Some(bridge) = state_for_keys.bridge.borrow().clone()
            && bridge.handle_key_down(virtual_key, lparam as isize)
        {
            unsafe {
                let _ = args.SetHandled(true);
            }
        }

        Ok(())
    }));

    unsafe {
        let mut token = 0i64;

        if controller
            .add_AcceleratorKeyPressed(&key_handler, &mut token)
            .is_ok()
        {
            tokens.accelerator_key_pressed = Some(token);
        }
    }

    Ok(WindowsPendingWebViewInstance {
        webview,
        host_state,
        initial_load_pending,
        tokens,
        initial_url: params.initial_url,
        background: params.background,
    })
}

fn serve_custom_scheme_request(
    environment: &ICoreWebView2Environment,
    documents: &HtmlDocumentRegistry,
    args: &ICoreWebView2WebResourceRequestedEventArgs,
) {
    let Ok(request) = (unsafe { args.Request() }) else {
        return;
    };

    let mut uri_pwstr = PWSTR::null();
    let mut method_pwstr = PWSTR::null();

    let uri = if unsafe { request.Uri(&mut uri_pwstr) }.is_ok() {
        take_pwstr(uri_pwstr)
    } else {
        String::new()
    };

    let method = if unsafe { request.Method(&mut method_pwstr) }.is_ok() {
        take_pwstr(method_pwstr)
    } else {
        "GET".to_string()
    };

    let resolved = resolve_html_scheme_response(documents, &uri, &method);

    let headers_text = if resolved.include_csp {
        let mut buf = String::new();

        for (index, &(key, value)) in HTML_RENDER_RESPONSE_HEADERS.iter().enumerate() {
            if index > 0 {
                buf.push_str("\r\n");
            }

            buf.push_str(key);
            buf.push_str(": ");
            buf.push_str(value);
        }

        buf
    } else {
        "Content-Type: text/plain; charset=utf-8".to_string()
    };

    let stream = unsafe { SHCreateMemStream(Some(resolved.body.as_bytes())) };

    let reason_hstring = HSTRING::from(resolved.reason);
    let headers_hstring = HSTRING::from(headers_text.as_str());

    // SAFETY: `environment` and `args` are live COM interfaces on the UI STA thread.
    if let Ok(response) = unsafe {
        environment.CreateWebResourceResponse(
            stream.as_ref(),
            i32::from(resolved.status_code),
            &reason_hstring,
            &headers_hstring,
        )
    } {
        unsafe {
            let _ = args.SetResponse(&response);
        }
    }
}

fn build_environment_options_struct() -> CoreWebView2EnvironmentOptions {
    let scheme = CoreWebView2CustomSchemeRegistration::new(HTML_RENDER_SCHEME.to_string());

    // SAFETY: No concurrent readers exist before turning `scheme` into a COM interface.
    unsafe {
        scheme.set_treat_as_secure(true);
        scheme.set_has_authority_component(true);
    }

    let options = CoreWebView2EnvironmentOptions::default();

    // SAFETY: No concurrent readers exist before passing `options` to WebView2.
    unsafe {
        options.set_exclusive_user_data_folder_access(true);
        options.set_is_custom_crash_reporting_enabled(false);
        options.set_are_browser_extensions_enabled(false);
        options.set_scheme_registrations(vec![Some(scheme.into())]);
    }

    options
}

fn build_environment_options() -> ICoreWebView2EnvironmentOptions {
    build_environment_options_struct().into()
}

fn detect_evergreen_webview2_runtime() -> bool {
    WEBVIEW2_REG_PATHS
        .iter()
        .any(|&(root, subkey)| has_valid_webview2_version(root, subkey))
}

fn has_valid_webview2_version(root: HKEY, subkey: PCWSTR) -> bool {
    let mut buf = [0u16; 128];
    let mut byte_len = (buf.len() * mem::size_of::<u16>()) as u32;

    // SAFETY: `buf` is writable for `byte_len` bytes and `RegGetValueW` NUL-terminates REG_SZ.
    let status = unsafe {
        RegGetValueW(
            root,
            subkey,
            w!("pv"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut byte_len),
        )
    };

    if status != ERROR_SUCCESS {
        return false;
    }

    let unit_len = (byte_len as usize / mem::size_of::<u16>()).min(buf.len());

    let nul_pos = buf[..unit_len]
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(unit_len);

    let version = String::from_utf16_lossy(&buf[..nul_pos]);
    let trimmed = version.trim();

    !trimmed.is_empty() && trimmed != "0.0.0.0"
}

fn extract_window_hwnd(window: &Window) -> Result<HWND, WebViewCreateError> {
    let handle = HasWindowHandle::window_handle(window).map_err(|err| {
        WebViewCreateError::Failed(SharedString::from(format!(
            "Failed to read host window handle: {err}"
        )))
    })?;

    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Ok(HWND(win32.hwnd.get() as *mut c_void)),
        _ => Err(WebViewCreateError::Unavailable(SharedString::new_static(
            "Host window does not expose a Win32 HWND for WebView2.",
        ))),
    }
}

fn rgba_bytes_to_webview2_color([r, g, b, a]: [u8; 4]) -> COREWEBVIEW2_COLOR {
    // `rgba_bytes` produces opaque alpha (255), matching WebView2's requirement that
    // `DefaultBackgroundColor` use only 0 or 255.
    COREWEBVIEW2_COLOR {
        A: a,
        R: r,
        G: g,
        B: b,
    }
}

fn strip_url_fragment(url: &str) -> &str {
    url.split_once('#').map_or(url, |(base, _)| base)
}

fn win32_mouse_event_kind(msg: u32) -> Option<COREWEBVIEW2_MOUSE_EVENT_KIND> {
    Some(match msg {
        WM_MOUSEMOVE => COREWEBVIEW2_MOUSE_EVENT_KIND_MOVE,
        WM_MOUSELEAVE => COREWEBVIEW2_MOUSE_EVENT_KIND_LEAVE,
        WM_LBUTTONDOWN => COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOWN,
        WM_LBUTTONUP => COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_UP,
        WM_LBUTTONDBLCLK => COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOUBLE_CLICK,
        WM_RBUTTONDOWN => COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_DOWN,
        WM_RBUTTONUP => COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_UP,
        WM_RBUTTONDBLCLK => COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_DOUBLE_CLICK,
        WM_MBUTTONDOWN => COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_DOWN,
        WM_MBUTTONUP => COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_UP,
        WM_MBUTTONDBLCLK => COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_DOUBLE_CLICK,
        WM_XBUTTONDOWN => COREWEBVIEW2_MOUSE_EVENT_KIND_X_BUTTON_DOWN,
        WM_XBUTTONUP => COREWEBVIEW2_MOUSE_EVENT_KIND_X_BUTTON_UP,
        WM_XBUTTONDBLCLK => COREWEBVIEW2_MOUSE_EVENT_KIND_X_BUTTON_DOUBLE_CLICK,
        _ => return None,
    })
}

fn win32_virtual_keys(wparam: usize) -> COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS {
    let mut keys = COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_NONE;

    if (wparam & MK_LBUTTON_MASK) != 0 {
        keys |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_LEFT_BUTTON;
    }

    if (wparam & MK_RBUTTON_MASK) != 0 {
        keys |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_RIGHT_BUTTON;
    }

    if (wparam & MK_SHIFT_MASK) != 0 {
        keys |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_SHIFT;
    }

    if (wparam & MK_CONTROL_MASK) != 0 {
        keys |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_CONTROL;
    }

    if (wparam & MK_MBUTTON_MASK) != 0 {
        keys |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_MIDDLE_BUTTON;
    }

    if (wparam & MK_XBUTTON1_MASK) != 0 {
        keys |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_X_BUTTON1;
    }

    if (wparam & MK_XBUTTON2_MASK) != 0 {
        keys |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_X_BUTTON2;
    }

    keys
}

fn resolve_user_data_dir(
    temp_dir: Option<&Path>,
    generation: u64,
) -> Result<PathBuf, WebViewCreateError> {
    let Some(base_dir) = temp_dir else {
        return Err(WebViewCreateError::Failed(SharedString::new_static(
            WEBVIEW2_TEMP_DIR_MISSING_MESSAGE,
        )));
    };

    Ok(base_dir.join(format!(
        "{WEBVIEW2_TEMP_DIR_PREFIX}{}-{generation}",
        process::id()
    )))
}

fn schedule_user_data_cleanup(background_executor: BackgroundExecutor, dir: PathBuf) {
    let timer_executor = background_executor.clone();

    background_executor
        .spawn(async move {
            for attempt in 0..5 {
                if !dir.exists() {
                    return;
                }

                if fs::remove_dir_all(&dir).is_ok() {
                    return;
                }

                if attempt < 4 {
                    timer_executor.timer(Duration::from_secs(1)).await;
                }
            }
        })
        .detach();
}

#[cfg(test)]
mod tests {
    use gpui::rgb;

    use super::*;

    #[test]
    fn converts_hsla_to_opaque_webview2_color() {
        let color = rgba_bytes_to_webview2_color(rgba_bytes(Rgba::from(Hsla::from(rgb(0x123456)))));

        assert_eq!(color.A, 255);
        assert_eq!(color.R, 0x12);
        assert_eq!(color.G, 0x34);
        assert_eq!(color.B, 0x56);
    }

    #[test]
    fn maps_win32_mouse_messages_and_modifiers() {
        assert_eq!(
            win32_mouse_event_kind(WM_LBUTTONDBLCLK),
            Some(COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOUBLE_CLICK)
        );
        assert_eq!(
            win32_mouse_event_kind(WM_MOUSELEAVE),
            Some(COREWEBVIEW2_MOUSE_EVENT_KIND_LEAVE)
        );
        assert_eq!(win32_mouse_event_kind(0), None);

        let keys = win32_virtual_keys(MK_LBUTTON_MASK | MK_CONTROL_MASK | MK_SHIFT_MASK);

        assert_eq!(
            keys,
            COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_LEFT_BUTTON
                | COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_CONTROL
                | COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_SHIFT
        );
    }

    #[test]
    fn builds_environment_options_with_secure_custom_scheme() {
        use webview2_com::IFixedEnvironmentOptions4;
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2EnvironmentOptions2, ICoreWebView2EnvironmentOptions3,
        };
        use windows_core_062::BOOL;

        let raw_options = build_environment_options_struct();

        let registrations = unsafe { raw_options.scheme_registrations() };

        assert_eq!(registrations.len(), 1);

        let registration = registrations[0]
            .as_ref()
            .expect("custom scheme registration present");

        let mut scheme_pwstr = PWSTR::null();
        let mut secure = BOOL::from(false);
        let mut has_authority = BOOL::from(false);

        unsafe {
            registration
                .SchemeName(&mut scheme_pwstr)
                .expect("SchemeName");

            registration
                .TreatAsSecure(&mut secure)
                .expect("TreatAsSecure");

            registration
                .HasAuthorityComponent(&mut has_authority)
                .expect("HasAuthorityComponent");
        }

        assert_eq!(take_pwstr(scheme_pwstr), HTML_RENDER_SCHEME);
        assert!(secure.as_bool());
        assert!(has_authority.as_bool());

        let options: ICoreWebView2EnvironmentOptions = raw_options.into();

        let opts2: ICoreWebView2EnvironmentOptions2 = options
            .cast()
            .expect("cast options to ICoreWebView2EnvironmentOptions2");

        let mut exclusive = BOOL::from(false);

        unsafe { opts2.ExclusiveUserDataFolderAccess(&mut exclusive) }
            .expect("query ExclusiveUserDataFolderAccess");

        assert!(exclusive.as_bool());

        let opts3: ICoreWebView2EnvironmentOptions3 = options
            .cast()
            .expect("cast options to ICoreWebView2EnvironmentOptions3");

        let mut crash_reporting = BOOL::from(true);

        unsafe { opts3.IsCustomCrashReportingEnabled(&mut crash_reporting) }
            .expect("query IsCustomCrashReportingEnabled");

        assert!(!crash_reporting.as_bool());

        let _: IFixedEnvironmentOptions4 = options
            .cast()
            .expect("cast options to IFixedEnvironmentOptions4");
    }

    #[test]
    fn rejects_missing_temp_dir_and_builds_profile_under_configured_dir() {
        assert_eq!(
            resolve_user_data_dir(None, 1),
            Err(WebViewCreateError::Failed(SharedString::new_static(
                WEBVIEW2_TEMP_DIR_MISSING_MESSAGE,
            )))
        );
        assert_eq!(
            WindowsWebViewBackend::prepare_off_thread(None),
            Err(WebViewCreateError::Failed(SharedString::new_static(
                WEBVIEW2_TEMP_DIR_MISSING_MESSAGE,
            )))
        );

        let configured = Path::new("app-data").join("Temp");

        let resolved =
            resolve_user_data_dir(Some(configured.as_path()), 7).expect("configured temp dir");

        assert_eq!(
            resolved,
            configured.join(format!("{WEBVIEW2_TEMP_DIR_PREFIX}{}-7", process::id()))
        );
    }
}
