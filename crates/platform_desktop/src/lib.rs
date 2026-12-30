//! Desktop GPUI platform bridges for OS thread-pool/runtime bootstrapping and embedded WebViews.
//!
//! Keeps `nmd_platform` headless and GPUI-free while isolating all GPUI + OS-SDK glue (such as
//! macOS `WKWebView`, Windows WebView2, and Windows default thread pool dispatchers) out of
//! UI and app crates.

pub mod runtime;
pub mod webview;
