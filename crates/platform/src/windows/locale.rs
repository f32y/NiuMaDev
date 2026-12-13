//! Windows user-locale detection via `kernel32::GetUserDefaultLocaleName`.

pub(crate) fn detect_platform_locale_tag() -> Option<String> {
    // kernel32::GetUserDefaultLocaleName returns a NUL-terminated BCP-47 tag (up to 85 UTF-16 units).
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserDefaultLocaleName(lp_locale_name: *mut u16, cch_locale_name: i32) -> i32;
    }

    let mut buffer = [0u16; 85];

    // SAFETY: `buffer` is valid writable storage for `buffer.len()` UTF-16 code units.
    let written = unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), buffer.len() as i32) };

    if written <= 1 {
        return None;
    }

    let len = (written as usize).saturating_sub(1).min(buffer.len());

    Some(String::from_utf16_lossy(&buffer[..len]))
}
