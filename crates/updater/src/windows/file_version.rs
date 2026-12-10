//! Reads named string entries from a Windows PE file's `VERSIONINFO` resource.

use std::ffi::{OsStr, c_void};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt as _;
use std::path::Path;
use std::{ptr, slice};

use windows_sys::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};

#[repr(C)]
#[derive(Clone, Copy)]
struct Translation {
    language: u16,
    code_page: u16,
}

/// Returns the string value stored under `key` in `path`'s version resource, or `None` when the
/// file has no readable version resource or does not define that key.
pub fn version_string(path: &Path, key: &str) -> Option<String> {
    let wide_path = encode_wide(path.as_os_str());
    let block = read_version_block(&wide_path)?;

    translations(&block)?.iter().find_map(|translation| {
        read_string(
            &block,
            &format!(
                "\\StringFileInfo\\{:04x}{:04x}\\{key}",
                translation.language, translation.code_page
            ),
        )
    })
}

fn encode_wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

fn read_version_block(path: &[u16]) -> Option<Vec<u8>> {
    let mut unused_handle = 0u32;

    // SAFETY: `path` is NUL-terminated and `unused_handle` is valid writable storage.
    let size = unsafe { GetFileVersionInfoSizeW(path.as_ptr(), &mut unused_handle) };

    if size == 0 {
        return None;
    }

    let mut block = vec![0u8; size as usize];

    // SAFETY: `block` has length `size` matching the previous `GetFileVersionInfoSizeW` call.
    let ok = unsafe { GetFileVersionInfoW(path.as_ptr(), 0, size, block.as_mut_ptr().cast()) };

    (ok != 0).then_some(block)
}

fn translations(block: &[u8]) -> Option<&[Translation]> {
    let (value, bytes) = query_value(block, "\\VarFileInfo\\Translation")?;
    let count = bytes as usize / size_of::<Translation>();

    // SAFETY: `value` points into `block` and `bytes` is the byte length of the translation array.
    (count > 0).then(|| unsafe { slice::from_raw_parts(value.cast::<Translation>(), count) })
}

fn read_string(block: &[u8], sub_block: &str) -> Option<String> {
    let (value, chars) = query_value(block, sub_block)?;

    // SAFETY: `value` points into `block` and `chars` is the UTF-16 code-unit count for string values.
    let raw = unsafe { slice::from_raw_parts(value.cast::<u16>(), chars as usize) };

    let text = raw.strip_suffix(&[0]).unwrap_or(raw);

    (!text.is_empty()).then(|| String::from_utf16_lossy(text))
}

fn query_value(block: &[u8], sub_block: &str) -> Option<(*const c_void, u32)> {
    let wide_sub_block = encode_wide(OsStr::new(sub_block));

    let mut value = ptr::null_mut();
    let mut length = 0u32;

    // SAFETY: `block` was populated by `GetFileVersionInfoW` and `wide_sub_block` is NUL-terminated.
    let found = unsafe {
        VerQueryValueW(
            block.as_ptr().cast(),
            wide_sub_block.as_ptr(),
            &mut value,
            &mut length,
        )
    };

    (found != 0 && !value.is_null() && length != 0).then_some((value.cast_const(), length))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use tempfile::TempDir;

    use super::version_string;

    #[test]
    fn reads_windows_system_dll_version_and_rejects_plain_files() {
        let kernel32 = Path::new(r"C:\Windows\System32\kernel32.dll");

        if kernel32.is_file() {
            assert!(version_string(kernel32, "FileVersion").is_some());
            assert!(version_string(kernel32, "NonExistentVersionKey").is_none());
        }

        let dir = TempDir::new().unwrap();
        let plain = dir.path().join("plain.txt");

        fs::write(&plain, b"not a pe file").unwrap();

        assert_eq!(version_string(&plain, "InternalVersion"), None);
        assert_eq!(
            version_string(&dir.path().join("missing.dll"), "InternalVersion"),
            None
        );
    }
}
