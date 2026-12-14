//! macOS preferred-language detection via CoreFoundation `CFLocaleCopyPreferredLanguages`.

use std::ffi::{CStr, c_char, c_void};

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFLocaleCopyPreferredLanguages() -> *const c_void;

    fn CFArrayGetCount(the_array: *const c_void) -> isize;

    fn CFArrayGetValueAtIndex(the_array: *const c_void, idx: isize) -> *const c_void;

    fn CFStringGetCString(
        the_string: *const c_void,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> bool;

    fn CFRelease(cf: *const c_void);
}

pub(crate) fn detect_platform_locale_tag() -> Option<String> {
    // SAFETY: `CFLocaleCopyPreferredLanguages` returns a newly retained CFArray of CFString
    // elements (or NULL), released unconditionally via `CFRelease` before returning.
    unsafe {
        let langs = CFLocaleCopyPreferredLanguages();

        if langs.is_null() {
            return None;
        }

        let result = if CFArrayGetCount(langs) > 0 {
            let first = CFArrayGetValueAtIndex(langs, 0);

            if first.is_null() {
                None
            } else {
                let mut buffer = [0 as c_char; 128];

                if CFStringGetCString(
                    first,
                    buffer.as_mut_ptr(),
                    buffer.len() as isize,
                    K_CF_STRING_ENCODING_UTF8,
                ) {
                    CStr::from_ptr(buffer.as_ptr())
                        .to_str()
                        .ok()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                } else {
                    None
                }
            }
        } else {
            None
        };

        CFRelease(langs);

        result
    }
}
