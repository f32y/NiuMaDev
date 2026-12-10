//! In-process COM server loaded by Windows Explorer to provide the NiuMaDev context menu entry.
//!
//! Its exported symbols are required only by the Windows shell, so non-Windows targets compile
//! this crate as an empty library to keep workspace builds portable.

#![allow(non_snake_case)]
#![cfg(windows)]

mod server;

use std::ffi::c_void;

#[unsafe(no_mangle)]
extern "system" fn DllMain(instance: *mut c_void, reason: u32, _reserved: *mut c_void) -> bool {
    server::dll_main(instance, reason)
}

#[unsafe(no_mangle)]
unsafe extern "system" fn DllGetClassObject(
    rclsid: *const c_void,
    riid: *const c_void,
    output: *mut *mut c_void,
) -> i32 {
    unsafe { server::dll_get_class_object(rclsid, riid, output) }
}

#[unsafe(no_mangle)]
extern "system" fn DllCanUnloadNow() -> i32 {
    server::dll_can_unload_now()
}
