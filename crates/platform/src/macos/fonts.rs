//! macOS targeted font-family probe via CoreText `CTFontDescriptorCreateMatchingFontDescriptor`.

use std::ffi::c_void;
use std::ptr;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;

    static kCFTypeDictionaryValueCallBacks: c_void;

    static kCFTypeSetCallBacks: c_void;

    fn CFStringCreateWithBytes(
        alloc: *const c_void,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external_representation: bool,
    ) -> *const c_void;

    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;

    fn CFSetCreate(
        allocator: *const c_void,
        values: *const *const c_void,
        num_values: isize,
        callbacks: *const c_void,
    ) -> *const c_void;

    fn CFRelease(cf: *const c_void);
}

#[link(name = "CoreText", kind = "framework")]
unsafe extern "C" {
    static kCTFontFamilyNameAttribute: *const c_void;

    fn CTFontDescriptorCreateWithAttributes(attributes: *const c_void) -> *const c_void;

    fn CTFontDescriptorCreateMatchingFontDescriptor(
        descriptor: *const c_void,
        mandatory_attributes: *const c_void,
    ) -> *const c_void;
}

pub(crate) fn probe_installed_font_families(candidates: &[&str]) -> Option<Vec<bool>> {
    // SAFETY: Every CoreFoundation/CoreText object created under the Create Rule is checked for
    // NULL and unconditionally released with `CFRelease` before returning.
    unsafe {
        let family_attr_key = kCTFontFamilyNameAttribute;

        if family_attr_key.is_null() {
            return None;
        }

        let mandatory_keys = [family_attr_key];

        let mandatory_set = CFSetCreate(
            ptr::null(),
            mandatory_keys.as_ptr(),
            1,
            &raw const kCFTypeSetCallBacks,
        );

        if mandatory_set.is_null() {
            return None;
        }

        let mut results = Vec::with_capacity(candidates.len());

        for &candidate in candidates {
            if candidate.starts_with('.') {
                results.push(true);

                continue;
            }

            let cf_name = CFStringCreateWithBytes(
                ptr::null(),
                candidate.as_ptr(),
                candidate.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
                false,
            );

            if cf_name.is_null() {
                results.push(false);

                continue;
            }

            let keys = [family_attr_key];
            let values = [cf_name];

            let attrs = CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            );

            let mut found = false;

            if !attrs.is_null() {
                let desc = CTFontDescriptorCreateWithAttributes(attrs);

                if !desc.is_null() {
                    let matched = CTFontDescriptorCreateMatchingFontDescriptor(desc, mandatory_set);

                    if !matched.is_null() {
                        found = true;

                        CFRelease(matched);
                    }

                    CFRelease(desc);
                }

                CFRelease(attrs);
            }

            CFRelease(cf_name);

            results.push(found);
        }

        CFRelease(mandatory_set);

        Some(results)
    }
}
