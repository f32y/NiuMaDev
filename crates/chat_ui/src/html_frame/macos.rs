//! Lazy-loaded macOS `WKWebView` backend composited via `gpui::NativeView`.
//!
//! `WebKit.framework` is **not** statically linked: `prepare_off_thread` opens it via
//! `dlopen` on a background thread the first time the user clicks Preview, keeping cold
//! app startup completely WebKit-free. All WebKit classes are resolved dynamically via
//! `AnyClass::get`.

use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::channel::mpsc;
use gpui::{App, BackgroundExecutor, Hsla, NativeView, SharedString, Window};
use nmd_base::id::HtmlRenderId;
use nmd_html_render::{
    HTML_RENDER_RESPONSE_HEADERS, HTML_RENDER_SCHEME, is_allowed_html_frame_navigation,
};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel};
use objc2::{class, msg_send, sel};

use crate::html_frame::backend::{
    HtmlDocumentRegistry, PendingCreate, PlatformPendingWebViewInstance, PlatformWebViewBackend,
    PlatformWebViewInstance, PlatformWebViewRuntime, WebViewCreateError, WebViewCreateParams,
    resolve_html_scheme_response,
};

const WEBKIT_FRAMEWORK_PATH: &CStr = c"/System/Library/Frameworks/WebKit.framework/WebKit";
const BRIDGE_HANDLER_NAME: &str = "nmdHtml";
const NS_UTF8_STRING_ENCODING: usize = 4;

const WK_NAVIGATION_ACTION_POLICY_CANCEL: isize = 0;
const WK_NAVIGATION_ACTION_POLICY_ALLOW: isize = 1;

static WEBKIT_LOADED: AtomicBool = AtomicBool::new(false);

pub(crate) struct MacWebViewBackend;

impl PlatformWebViewBackend for MacWebViewBackend {
    type Runtime = MacWebKitRuntime;

    fn prepare_off_thread(_temp_dir: Option<&Path>) -> Result<(), WebViewCreateError> {
        if WEBKIT_LOADED.load(Ordering::Acquire) {
            return Ok(());
        }

        // SAFETY: Passing a static NUL-terminated path with RTLD_LAZY | RTLD_LOCAL loads
        // WebKit.framework on demand without polluting global symbols.
        let handle = unsafe {
            libc::dlopen(
                WEBKIT_FRAMEWORK_PATH.as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_LOCAL,
            )
        };

        if handle.is_null() {
            return Err(WebViewCreateError::Unavailable(SharedString::from(
                "WebKit.framework could not be loaded on this macOS system.",
            )));
        }

        WEBKIT_LOADED.store(true, Ordering::Release);

        Ok(())
    }

    fn init_runtime(
        _background_executor: BackgroundExecutor,
        _temp_dir: Option<PathBuf>,
    ) -> PendingCreate<Self::Runtime> {
        // SAFETY: `pthread_main_np` is a thread-safe BSD/macOS libc query requiring no preconditions.
        // WebKit's `WKProcessPool` / `WKWebsiteDataStore` abort with SIGTRAP if allocated off the
        // macOS main thread (such as inside Cargo worker test threads).
        if unsafe { libc::pthread_main_np() } == 0 {
            return PendingCreate::Ready(Err(WebViewCreateError::Unavailable(SharedString::from(
                "WebKit runtime must be initialized on the macOS main thread.",
            ))));
        }

        let pool_cls = match AnyClass::get(c"WKProcessPool") {
            Some(cls) => cls,
            None => {
                return PendingCreate::Ready(Err(WebViewCreateError::Unavailable(
                    SharedString::from("WKProcessPool class unavailable after loading WebKit."),
                )));
            }
        };

        let store_cls = match AnyClass::get(c"WKWebsiteDataStore") {
            Some(cls) => cls,
            None => {
                return PendingCreate::Ready(Err(WebViewCreateError::Unavailable(
                    SharedString::from(
                        "WKWebsiteDataStore class unavailable after loading WebKit.",
                    ),
                )));
            }
        };

        // SAFETY: Called on the main thread after WebKit.framework was loaded.
        let (process_pool, data_store) = unsafe {
            let pool_alloc: Allocated<AnyObject> = msg_send![pool_cls, alloc];
            let process_pool: Retained<AnyObject> = msg_send![pool_alloc, init];
            let data_store: Retained<AnyObject> = msg_send![store_cls, nonPersistentDataStore];
            (process_pool, data_store)
        };

        PendingCreate::Ready(Ok(MacWebKitRuntime {
            process_pool: Some(process_pool),
            data_store: Some(data_store),
        }))
    }
}

pub(crate) struct MacWebKitRuntime {
    process_pool: Option<Retained<AnyObject>>,
    data_store: Option<Retained<AnyObject>>,
}

pub(crate) struct ReadyMacWebViewInstance(MacWebViewInstance);

impl PlatformPendingWebViewInstance for ReadyMacWebViewInstance {
    type Instance = MacWebViewInstance;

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

impl PlatformWebViewRuntime for MacWebKitRuntime {
    type Instance = MacWebViewInstance;

    type Pending = ReadyMacWebViewInstance;

    fn begin_create_instance(
        &mut self,
        params: WebViewCreateParams,
        window: &mut Window,
        cx: &mut App,
    ) -> PendingCreate<Self::Pending> {
        PendingCreate::Ready(
            self.create_instance_sync(params, window, cx)
                .map(ReadyMacWebViewInstance),
        )
    }

    fn shutdown(&mut self) {
        self.process_pool = None;
        self.data_store = None;
    }
}

impl MacWebKitRuntime {
    fn create_instance_sync(
        &mut self,
        params: WebViewCreateParams,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<MacWebViewInstance, WebViewCreateError> {
        let config_cls = AnyClass::get(c"WKWebViewConfiguration").ok_or_else(|| {
            WebViewCreateError::Failed(SharedString::from("WKWebViewConfiguration unavailable."))
        })?;
        let webview_cls = custom_wk_webview_class().ok_or_else(|| {
            WebViewCreateError::Failed(SharedString::from("WKWebView class unavailable."))
        })?;
        let scheme_handler = create_scheme_handler(Rc::clone(&params.documents));
        let nav_delegate = create_nav_delegate(params.render_id.clone());
        let bridge_handler = create_bridge_handler(params.bridge_tx);

        // SAFETY: All AppKit/WebKit object creation and configuration occur on the main thread.
        let web_view: Retained<AnyObject> = unsafe {
            let cfg_alloc: Allocated<AnyObject> = msg_send![config_cls, alloc];
            let configuration: Retained<AnyObject> = msg_send![cfg_alloc, init];

            if let Some(pool) = &self.process_pool {
                let _: () = msg_send![&*configuration, setProcessPool: &**pool];
            }
            if let Some(store) = &self.data_store {
                let _: () = msg_send![&*configuration, setWebsiteDataStore: &**store];
            }

            let scheme_str = ns_string_from_str(HTML_RENDER_SCHEME);

            let _: () = msg_send![
                &*configuration,
                setURLSchemeHandler: &*scheme_handler,
                forURLScheme: &*scheme_str
            ];

            let ucc: Retained<AnyObject> = msg_send![&*configuration, userContentController];
            let handler_name = ns_string_from_str(BRIDGE_HANDLER_NAME);

            let _: () = msg_send![
                &*ucc,
                addScriptMessageHandler: &*bridge_handler,
                name: &*handler_name
            ];

            let wv_alloc: Allocated<AnyObject> = msg_send![webview_cls, alloc];
            let zero_rect = CGRect::ZERO;

            let web_view: Retained<AnyObject> = msg_send![
                wv_alloc,
                initWithFrame: zero_rect,
                configuration: &*configuration
            ];
            set_allow_scroll_ivar(&web_view, params.allow_internal_scroll);
            let _: () = msg_send![&*web_view, setNavigationDelegate: &*nav_delegate];
            let _: () = msg_send![&*web_view, setUIDelegate: &*nav_delegate];

            // Prevent macOS default white flash while resizing; GPUI paints our themed background.
            let no_bg: Retained<AnyObject> = msg_send![class!(NSNumber), numberWithBool: false];
            let key = ns_string_from_str("drawsBackground");
            let _: () = msg_send![&*web_view, setValue: &*no_bg, forKey: &*key];
            load_url(&web_view, &params.initial_url);

            web_view
        };

        // SAFETY: `web_view` is a live `WKWebView` (`NSView` subclass) not in any view hierarchy.
        let native_view = unsafe { NativeView::new(NonNull::from(&*web_view).cast(), window, cx) }
            .map_err(|err| WebViewCreateError::Failed(SharedString::from(err.to_string())))?;
        native_view.set_background(params.background, cx);

        Ok(MacWebViewInstance {
            native_view: Some(native_view),
            web_view: Some(web_view),
            scheme_handler: Some(scheme_handler),
            nav_delegate: Some(nav_delegate),
            bridge_handler: Some(bridge_handler),
        })
    }
}

pub(crate) struct MacWebViewInstance {
    native_view: Option<NativeView>,
    web_view: Option<Retained<AnyObject>>,
    scheme_handler: Option<Retained<AnyObject>>,
    nav_delegate: Option<Retained<AnyObject>>,
    bridge_handler: Option<Retained<AnyObject>>,
}

impl PlatformWebViewInstance for MacWebViewInstance {
    fn native_view(&self) -> Option<NativeView> {
        self.native_view.clone()
    }

    fn set_background(&self, color: Hsla, cx: &mut App) {
        if let Some(native_view) = &self.native_view {
            native_view.set_background(color, cx);
        }
    }

    fn set_allow_internal_scroll(&self, allow: bool) {
        if let Some(web_view) = &self.web_view {
            // SAFETY: `web_view` is an instance of `NmdHtmlWKWebView`.
            unsafe { set_allow_scroll_ivar(web_view, allow) };
        }
    }

    fn eval_script(&self, script: &str) {
        if let Some(web_view) = &self.web_view {
            // SAFETY: Runs on the main thread against a live `WKWebView`. Passing `RawBlockPtr`
            // matches ObjC's `@?` block encoding verified by `objc2` in debug builds.
            unsafe {
                let js = ns_string_from_str(script);
                let _: () = msg_send![
                    &**web_view,
                    evaluateJavaScript: &*js,
                    completionHandler: RawBlockPtr::NULL
                ];
            }
        }
    }

    fn reload(&self, url: &str) {
        if let Some(nav_delegate) = &self.nav_delegate {
            reset_nav_delegate_initial_load(nav_delegate);
        }
        if let Some(web_view) = &self.web_view {
            // SAFETY: Runs on the main thread against a live `WKWebView`.
            unsafe { load_url(web_view, url) };
        }
    }

    fn destroy(&mut self) {
        if let Some(web_view) = self.web_view.take() {
            // SAFETY: Break all retain cycles (`WKUserContentController` retains script handlers)
            // and stop network/JS activity before dropping the view so WebContent can terminate.
            unsafe {
                let _: () = msg_send![&*web_view, stopLoading];
                let _: () = msg_send![&*web_view, setNavigationDelegate: ptr::null::<AnyObject>()];
                let _: () = msg_send![&*web_view, setUIDelegate: ptr::null::<AnyObject>()];

                let config: *mut AnyObject = msg_send![&*web_view, configuration];

                if !config.is_null() {
                    let ucc: *mut AnyObject = msg_send![config, userContentController];

                    if !ucc.is_null() {
                        let handler_name = ns_string_from_str(BRIDGE_HANDLER_NAME);
                        let _: () = msg_send![
                            ucc,
                            removeScriptMessageHandlerForName: &*handler_name
                        ];
                        let _: () = msg_send![ucc, removeAllUserScripts];
                    }
                }
            }
        }

        // Dropping `NativeView` removes the view from its GPUI superview and restores first
        // responder cleanly before clearing ivars and dropping Objective-C references.
        self.native_view = None;

        // Deterministically drop boxed Rust ivars on the UI thread now (including the non-Send
        // `Rc<HtmlDocumentRegistry>`) so later ObjC autorelease/dealloc on any queue is a no-op.
        if let Some(handler) = self.scheme_handler.take() {
            unsafe { drop_boxed_ivar::<Rc<HtmlDocumentRegistry>>(&handler, DOCS_IVAR) };
        }
        if let Some(delegate) = self.nav_delegate.take() {
            unsafe { drop_boxed_ivar::<NavGuardState>(&delegate, NAV_STATE_IVAR) };
        }

        if let Some(bridge) = self.bridge_handler.take() {
            unsafe {
                drop_boxed_ivar::<mpsc::UnboundedSender<String>>(&bridge, BRIDGE_SENDER_IVAR);
            }
        }
    }
}

impl Drop for MacWebViewInstance {
    fn drop(&mut self) {
        self.destroy();
    }
}

// ---------------------------------------------------------------------------
// Objective-C helper types & runtime subclasses
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

impl CGRect {
    const ZERO: Self = Self {
        origin: CGPoint { x: 0.0, y: 0.0 },
        size: CGSize {
            width: 0.0,
            height: 0.0,
        },
    };
}

// SAFETY: `CGRect` matches CoreGraphics `CGRect` layout (`{CGRect={CGPoint=dd}{CGSize=dd}}`).
unsafe impl objc2::Encode for CGPoint {
    const ENCODING: objc2::Encoding =
        objc2::Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}

unsafe impl objc2::Encode for CGSize {
    const ENCODING: objc2::Encoding =
        objc2::Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}

unsafe impl objc2::Encode for CGRect {
    const ENCODING: objc2::Encoding =
        objc2::Encoding::Struct("CGRect", &[CGPoint::ENCODING, CGSize::ENCODING]);
}

/// Nullable raw Objective-C block pointer with the exact `@?` encoding expected by `objc2`
/// message verification in debug builds.
#[repr(transparent)]
#[derive(Clone, Copy)]
struct RawBlockPtr(*mut c_void);

impl RawBlockPtr {
    const NULL: Self = Self(ptr::null_mut());
}

// SAFETY: `RawBlockPtr` is ABI-identical to an Objective-C block pointer (`@?`).
unsafe impl objc2::Encode for RawBlockPtr {
    const ENCODING: objc2::Encoding = objc2::Encoding::Block;
}

/// Standard Apple Objective-C block layout (`Block_literal_1`) for invoking
/// `decisionHandler(WKNavigationActionPolicy)`.
#[repr(C)]
struct ObjCBlockPolicy {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: unsafe extern "C" fn(*mut c_void, isize),
}

const ALLOW_SCROLL_IVAR: &CStr = c"nmd_allow_scroll";

fn custom_wk_webview_class() -> Option<&'static AnyClass> {
    static CLASS: OnceLock<Option<&'static AnyClass>> = OnceLock::new();

    *CLASS.get_or_init(|| {
        let super_cls = AnyClass::get(c"WKWebView")?;
        let name = c"NmdHtmlWKWebView";

        if let Some(existing) = AnyClass::get(name) {
            return Some(existing);
        }

        let mut builder = ClassBuilder::new(name, super_cls)?;
        builder.add_ivar::<u8>(ALLOW_SCROLL_IVAR);

        extern "C" fn scroll_wheel(this: &AnyObject, _: Sel, event: *mut AnyObject) {
            let allow_internal = this
                .class()
                .instance_variable(ALLOW_SCROLL_IVAR)
                .is_some_and(|ivar| unsafe { *ivar.load::<u8>(this) } != 0);

            unsafe {
                if allow_internal {
                    if let Some(super_cls) = AnyClass::get(c"WKWebView") {
                        let _: () = msg_send![super(this, super_cls), scrollWheel: event];
                    }
                } else {
                    let next: *mut AnyObject = msg_send![this, nextResponder];
                    if !next.is_null() {
                        let _: () = msg_send![next, scrollWheel: event];
                    }
                }
            }
        }

        // SAFETY: Selector matches `-[NSResponder scrollWheel:]`.
        unsafe {
            builder.add_method(
                sel!(scrollWheel:),
                scroll_wheel as extern "C" fn(_, Sel, *mut AnyObject),
            );
        }

        Some(builder.register())
    })
}

unsafe fn set_allow_scroll_ivar(web_view: &AnyObject, allow: bool) {
    if let Some(ivar) = web_view.class().instance_variable(ALLOW_SCROLL_IVAR) {
        unsafe {
            ivar.load_ptr::<u8>(web_view).write(u8::from(allow));
        }
    }
}

unsafe fn ns_string_from_str(text: &str) -> Retained<AnyObject> {
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class!(NSString), alloc];

        msg_send![
            alloc,
            initWithBytes: text.as_ptr().cast::<c_void>(),
            length: text.len(),
            encoding: NS_UTF8_STRING_ENCODING
        ]
    }
}

unsafe fn str_from_ns_string(ns: *mut AnyObject) -> Option<String> {
    if ns.is_null() {
        return None;
    }

    unsafe {
        let ptr: *const c_char = msg_send![ns, UTF8String];
        if ptr.is_null() {
            return None;
        }
        Some(CStr::from_ptr(ptr).to_string_lossy().into_owned())
    }
}

unsafe fn load_url(web_view: &AnyObject, url: &str) {
    unsafe {
        let url_str = ns_string_from_str(url);
        let ns_url: *mut AnyObject = msg_send![class!(NSURL), URLWithString: &*url_str];

        if ns_url.is_null() {
            return;
        }

        let request: Retained<AnyObject> = msg_send![class!(NSURLRequest), requestWithURL: ns_url];
        let _: *mut AnyObject = msg_send![web_view, loadRequest: &*request];
    }
}

unsafe fn drop_boxed_ivar<T>(obj: &AnyObject, name: &CStr) {
    if let Some(ivar) = obj.class().instance_variable(name) {
        unsafe {
            let ptr_slot = ivar.load_ptr::<*mut c_void>(obj);
            let raw = ptr_slot.read();
            ptr_slot.write(ptr::null_mut());
            if !raw.is_null() {
                drop(Box::from_raw(raw.cast::<T>()));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// WKURLSchemeHandler (`nmd-html://render/<sha256>`)
// ---------------------------------------------------------------------------

const DOCS_IVAR: &CStr = c"nmd_docs";

fn create_scheme_handler(documents: Rc<HtmlDocumentRegistry>) -> Retained<AnyObject> {
    static CLASS: OnceLock<&'static AnyClass> = OnceLock::new();

    let cls = *CLASS.get_or_init(|| {
        let name = c"NmdHtmlSchemeHandler";

        if let Some(existing) = AnyClass::get(name) {
            return existing;
        }

        let mut builder =
            ClassBuilder::new(name, class!(NSObject)).expect("register NmdHtmlSchemeHandler");
        builder.add_ivar::<*mut c_void>(DOCS_IVAR);

        extern "C" fn start_task(
            this: &AnyObject,
            _: Sel,
            _web_view: *mut AnyObject,
            task: *mut AnyObject,
        ) {
            if task.is_null() {
                return;
            }
            let Some(ivar) = this.class().instance_variable(DOCS_IVAR) else {
                return;
            };

            // SAFETY: `ivar` holds a live `Box<Rc<HtmlDocumentRegistry>>` on the main thread
            // until `MacWebViewInstance::destroy` or `dealloc`.
            unsafe {
                let raw = *ivar.load::<*mut c_void>(this);

                if raw.is_null() {
                    return;
                }

                let docs = &*raw.cast::<Rc<HtmlDocumentRegistry>>();
                let request: *mut AnyObject = msg_send![task, request];
                let ns_url: *mut AnyObject = msg_send![request, URL];
                let abs_url: *mut AnyObject = msg_send![ns_url, absoluteString];
                let method_ns: *mut AnyObject = msg_send![request, HTTPMethod];

                let url_str = str_from_ns_string(abs_url).unwrap_or_default();
                let method = str_from_ns_string(method_ns).unwrap_or_else(|| "GET".to_string());

                let resolved = resolve_html_scheme_response(docs, &url_str, &method);
                let status = resolved.status_code as isize;
                let body_slice = resolved.body.as_bytes();
                let include_csp = resolved.include_csp;

                let headers: Retained<AnyObject> = msg_send![class!(NSMutableDictionary), new];

                if include_csp {
                    for &(k, v) in HTML_RENDER_RESPONSE_HEADERS {
                        let key = ns_string_from_str(k);
                        let val = ns_string_from_str(v);
                        let _: () = msg_send![&*headers, setObject: &*val, forKey: &*key];
                    }
                } else {
                    let key = ns_string_from_str("Content-Type");
                    let val = ns_string_from_str("text/plain; charset=utf-8");
                    let _: () = msg_send![&*headers, setObject: &*val, forKey: &*key];
                }

                let http_ver = ns_string_from_str("HTTP/1.1");
                let resp_alloc: Allocated<AnyObject> = msg_send![class!(NSHTTPURLResponse), alloc];

                let response: Option<Retained<AnyObject>> = msg_send![
                    resp_alloc,
                    initWithURL: ns_url,
                    statusCode: status,
                    HTTPVersion: &*http_ver,
                    headerFields: &*headers
                ];

                let Some(response) = response else {
                    let _: () = msg_send![task, didFinish];
                    return;
                };

                let _: () = msg_send![task, didReceiveResponse: &*response];

                if !body_slice.is_empty() {
                    let data: Retained<AnyObject> = msg_send![
                        class!(NSData),
                        dataWithBytes: body_slice.as_ptr().cast::<c_void>(),
                        length: body_slice.len()
                    ];
                    let _: () = msg_send![task, didReceiveData: &*data];
                }

                let _: () = msg_send![task, didFinish];
            }
        }

        extern "C" fn stop_task(
            _this: &AnyObject,
            _: Sel,
            _web_view: *mut AnyObject,
            _task: *mut AnyObject,
        ) {
            // Responses are served synchronously from memory, so cancellation is a no-op.
        }

        extern "C" fn dealloc_handler(this: &AnyObject, _: Sel) {
            unsafe {
                drop_boxed_ivar::<Rc<HtmlDocumentRegistry>>(this, DOCS_IVAR);
                let _: () = msg_send![super(this, class!(NSObject)), dealloc];
            }
        }

        unsafe {
            builder.add_method(
                sel!(webView:startURLSchemeTask:),
                start_task as extern "C" fn(_, Sel, *mut AnyObject, *mut AnyObject),
            );
            builder.add_method(
                sel!(webView:stopURLSchemeTask:),
                stop_task as extern "C" fn(_, Sel, *mut AnyObject, *mut AnyObject),
            );
            builder.add_method(sel!(dealloc), dealloc_handler as extern "C" fn(_, Sel));
        }

        builder.register()
    });

    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![cls, alloc];
        let obj: Retained<AnyObject> = msg_send![alloc, init];

        if let Some(ivar) = cls.instance_variable(DOCS_IVAR) {
            ivar.load_ptr::<*mut c_void>(&obj)
                .write(Box::into_raw(Box::new(documents)).cast());
        }

        obj
    }
}

// ---------------------------------------------------------------------------
// WKNavigationDelegate + WKUIDelegate (navigation & popup guard)
// ---------------------------------------------------------------------------

const NAV_STATE_IVAR: &CStr = c"nmd_nav_state";

struct NavGuardState {
    expected_render_id: HtmlRenderId,
    initial_load_pending: AtomicBool,
}

fn create_nav_delegate(expected_render_id: HtmlRenderId) -> Retained<AnyObject> {
    static CLASS: OnceLock<&'static AnyClass> = OnceLock::new();

    let cls = *CLASS.get_or_init(|| {
        let name = c"NmdHtmlNavDelegate";

        if let Some(existing) = AnyClass::get(name) {
            return existing;
        }

        let mut builder =
            ClassBuilder::new(name, class!(NSObject)).expect("register NmdHtmlNavDelegate");
        builder.add_ivar::<*mut c_void>(NAV_STATE_IVAR);

        extern "C" fn decide_policy(
            this: &AnyObject,
            _: Sel,
            _web_view: *mut AnyObject,
            navigation_action: *mut AnyObject,
            decision_handler: RawBlockPtr,
        ) {
            let mut allow = false;

            if !navigation_action.is_null()
                && let Some(ivar) = this.class().instance_variable(NAV_STATE_IVAR)
            {
                unsafe {
                    let raw = *ivar.load::<*mut c_void>(this);

                    if !raw.is_null() {
                        let state = &*raw.cast::<NavGuardState>();
                        let request: *mut AnyObject = msg_send![navigation_action, request];
                        let ns_url: *mut AnyObject = msg_send![request, URL];
                        let abs_url: *mut AnyObject = msg_send![ns_url, absoluteString];

                        if let Some(url_str) = str_from_ns_string(abs_url) {
                            let initial_pending =
                                state.initial_load_pending.load(Ordering::Acquire);

                            if is_allowed_html_frame_navigation(
                                &state.expected_render_id,
                                &url_str,
                                initial_pending,
                            ) {
                                if initial_pending {
                                    state.initial_load_pending.store(false, Ordering::Release);
                                }
                                allow = true;
                            }
                        }
                    }
                }
            }

            if !decision_handler.0.is_null() {
                let policy = if allow {
                    WK_NAVIGATION_ACTION_POLICY_ALLOW
                } else {
                    WK_NAVIGATION_ACTION_POLICY_CANCEL
                };

                // SAFETY: WebKit passes a valid Objective-C block with `void (^)(NSInteger)`.
                unsafe {
                    let block = &*(decision_handler.0 as *const ObjCBlockPolicy);
                    (block.invoke)(decision_handler.0, policy);
                }
            }
        }

        extern "C" fn deny_popup(
            _this: &AnyObject,
            _: Sel,
            _web_view: *mut AnyObject,
            _configuration: *mut AnyObject,
            _navigation_action: *mut AnyObject,
            _window_features: *mut AnyObject,
        ) -> *mut AnyObject {
            ptr::null_mut()
        }

        extern "C" fn dealloc_delegate(this: &AnyObject, _: Sel) {
            unsafe {
                drop_boxed_ivar::<NavGuardState>(this, NAV_STATE_IVAR);
                let _: () = msg_send![super(this, class!(NSObject)), dealloc];
            }
        }

        unsafe {
            builder.add_method(
                sel!(webView:decidePolicyForNavigationAction:decisionHandler:),
                decide_policy as extern "C" fn(_, Sel, *mut AnyObject, *mut AnyObject, RawBlockPtr),
            );

            builder.add_method(
                sel!(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:),
                deny_popup
                    as extern "C" fn(
                        _,
                        Sel,
                        *mut AnyObject,
                        *mut AnyObject,
                        *mut AnyObject,
                        *mut AnyObject,
                    ) -> *mut AnyObject,
            );

            builder.add_method(sel!(dealloc), dealloc_delegate as extern "C" fn(_, Sel));
        }

        builder.register()
    });

    let state = NavGuardState {
        expected_render_id,
        initial_load_pending: AtomicBool::new(true),
    };

    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![cls, alloc];
        let obj: Retained<AnyObject> = msg_send![alloc, init];

        if let Some(ivar) = cls.instance_variable(NAV_STATE_IVAR) {
            ivar.load_ptr::<*mut c_void>(&obj)
                .write(Box::into_raw(Box::new(state)).cast());
        }

        obj
    }
}

fn reset_nav_delegate_initial_load(delegate: &AnyObject) {
    if let Some(ivar) = delegate.class().instance_variable(NAV_STATE_IVAR) {
        unsafe {
            let raw = *ivar.load::<*mut c_void>(delegate);
            if !raw.is_null() {
                let state = &*raw.cast::<NavGuardState>();
                state.initial_load_pending.store(true, Ordering::Release);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// WKScriptMessageHandler (`window.webkit.messageHandlers.nmdHtml`)
// ---------------------------------------------------------------------------

const BRIDGE_SENDER_IVAR: &CStr = c"nmd_bridge_sender";

fn create_bridge_handler(sender: mpsc::UnboundedSender<String>) -> Retained<AnyObject> {
    static CLASS: OnceLock<&'static AnyClass> = OnceLock::new();

    let cls = *CLASS.get_or_init(|| {
        let name = c"NmdHtmlBridgeHandler";

        if let Some(existing) = AnyClass::get(name) {
            return existing;
        }

        let mut builder =
            ClassBuilder::new(name, class!(NSObject)).expect("register NmdHtmlBridgeHandler");
        builder.add_ivar::<*mut c_void>(BRIDGE_SENDER_IVAR);

        extern "C" fn did_receive_message(
            this: &AnyObject,
            _: Sel,
            _controller: *mut AnyObject,
            message: *mut AnyObject,
        ) {
            if message.is_null() {
                return;
            }
            let Some(ivar) = this.class().instance_variable(BRIDGE_SENDER_IVAR) else {
                return;
            };

            unsafe {
                let raw = *ivar.load::<*mut c_void>(this);

                if raw.is_null() {
                    return;
                }

                let sender = &*raw.cast::<mpsc::UnboundedSender<String>>();
                let body: *mut AnyObject = msg_send![message, body];

                if body.is_null() {
                    return;
                }

                let is_str: Bool = msg_send![body, isKindOfClass: class!(NSString)];

                if !is_str.as_bool() {
                    return;
                }
                let Some(json_str) = str_from_ns_string(body) else {
                    return;
                };

                let _ = sender.unbounded_send(json_str);
            }
        }

        extern "C" fn dealloc_bridge(this: &AnyObject, _: Sel) {
            unsafe {
                drop_boxed_ivar::<mpsc::UnboundedSender<String>>(this, BRIDGE_SENDER_IVAR);
                let _: () = msg_send![super(this, class!(NSObject)), dealloc];
            }
        }

        unsafe {
            builder.add_method(
                sel!(userContentController:didReceiveScriptMessage:),
                did_receive_message as extern "C" fn(_, Sel, *mut AnyObject, *mut AnyObject),
            );
            builder.add_method(sel!(dealloc), dealloc_bridge as extern "C" fn(_, Sel));
        }

        builder.register()
    });

    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![cls, alloc];
        let obj: Retained<AnyObject> = msg_send![alloc, init];

        if let Some(ivar) = cls.instance_variable(BRIDGE_SENDER_IVAR) {
            ivar.load_ptr::<*mut c_void>(&obj)
                .write(Box::into_raw(Box::new(sender)).cast());
        }

        obj
    }
}
