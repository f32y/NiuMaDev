//! Windows DPAPI secret-key sealing (`CryptProtectData` / `CryptUnprotectData`).

use std::ffi::c_void;
use std::{ptr, slice};

use crate::secret_protect::SECRET_KEY_BYTES;

const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x01;
const DPAPI_ENTROPY: &[u8] = b"NiuMaDev.SecretKey.v3";

#[repr(C)]
struct DataBlob {
    cb_data: u32,
    pb_data: *mut u8,
}

struct LocalAllocGuard {
    ptr: *mut u8,
    len: usize,
    zeroize: bool,
}

impl Drop for LocalAllocGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` was allocated by CryptProtectData/CryptUnprotectData via LocalAlloc.
            unsafe {
                if self.zeroize && self.len > 0 {
                    ptr::write_bytes(self.ptr, 0, self.len);
                }

                LocalFree(self.ptr.cast());
            }
        }
    }
}

#[link(name = "crypt32")]
unsafe extern "system" {
    fn CryptProtectData(
        p_data_in: *const DataBlob,
        sz_data_descr: *const u16,
        p_optional_entropy: *const DataBlob,
        pv_reserved: *mut c_void,
        p_prompt_struct: *mut c_void,
        dw_flags: u32,
        p_data_out: *mut DataBlob,
    ) -> i32;

    fn CryptUnprotectData(
        p_data_in: *const DataBlob,
        ppsz_data_descr: *mut *mut u16,
        p_optional_entropy: *const DataBlob,
        pv_reserved: *mut c_void,
        p_prompt_struct: *mut c_void,
        dw_flags: u32,
        p_data_out: *mut DataBlob,
    ) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
}

pub(crate) fn protect(key: &[u8; SECRET_KEY_BYTES]) -> Result<Vec<u8>, String> {
    let input = DataBlob {
        cb_data: key.len() as u32,
        pb_data: key.as_ptr().cast_mut(),
    };

    let entropy = DataBlob {
        cb_data: DPAPI_ENTROPY.len() as u32,
        pb_data: DPAPI_ENTROPY.as_ptr().cast_mut(),
    };

    let mut output = DataBlob {
        cb_data: 0,
        pb_data: ptr::null_mut(),
    };

    // SAFETY: Input and entropy slices stay alive for the duration of the FFI call.
    let ok = unsafe {
        CryptProtectData(
            &input,
            ptr::null(),
            &entropy,
            ptr::null_mut(),
            ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };

    if ok == 0 || output.pb_data.is_null() {
        return Err("Windows DPAPI CryptProtectData failed".to_string());
    }

    let len = output.cb_data as usize;

    let _guard = LocalAllocGuard {
        ptr: output.pb_data,
        len,
        zeroize: false,
    };

    // SAFETY: `output.pb_data` is valid for `len` initialized bytes until `_guard` drops.
    let bytes = unsafe { slice::from_raw_parts(output.pb_data, len) };

    Ok(bytes.to_vec())
}

pub(crate) fn unprotect(blob: &[u8]) -> Result<[u8; SECRET_KEY_BYTES], String> {
    if blob.is_empty() {
        return Err("Windows DPAPI secret key payload is empty".to_string());
    }

    let input = DataBlob {
        cb_data: u32::try_from(blob.len())
            .map_err(|_| "DPAPI secret key blob too large".to_string())?,
        pb_data: blob.as_ptr().cast_mut(),
    };

    let entropy = DataBlob {
        cb_data: DPAPI_ENTROPY.len() as u32,
        pb_data: DPAPI_ENTROPY.as_ptr().cast_mut(),
    };

    let mut output = DataBlob {
        cb_data: 0,
        pb_data: ptr::null_mut(),
    };

    // SAFETY: Input and entropy slices stay alive for the duration of the FFI call.
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            ptr::null_mut(),
            &entropy,
            ptr::null_mut(),
            ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };

    if ok == 0 || output.pb_data.is_null() {
        return Err("Windows DPAPI CryptUnprotectData failed".to_string());
    }

    let len = output.cb_data as usize;

    let _guard = LocalAllocGuard {
        ptr: output.pb_data,
        len,
        zeroize: true,
    };

    if len != SECRET_KEY_BYTES {
        return Err(format!(
            "Windows DPAPI unprotected {len} bytes, expected {SECRET_KEY_BYTES}"
        ));
    }

    // SAFETY: `output.pb_data` is valid for `SECRET_KEY_BYTES` bytes until `_guard` zeroizes and frees it.
    let bytes = unsafe { slice::from_raw_parts(output.pb_data, SECRET_KEY_BYTES) };

    let mut key = [0u8; SECRET_KEY_BYTES];

    key.copy_from_slice(bytes);

    Ok(key)
}
