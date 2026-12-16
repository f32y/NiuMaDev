#![allow(non_camel_case_types)]
#![allow(non_snake_case)]
#![allow(non_upper_case_globals)]
#![allow(clippy::all)]
#![allow(rustdoc::all)]

mod bindings;

use std::ops::Deref;

pub use bindings::*;

/// Style flag bit masks from `ghostty/vt/style.h` (bindgen skips C-cast macros).
pub const STYLE_FLAG_BOLD: StyleFlags = 1 << 0;
pub const STYLE_FLAG_ITALIC: StyleFlags = 1 << 1;
pub const STYLE_FLAG_FAINT: StyleFlags = 1 << 2;
pub const STYLE_FLAG_BLINK: StyleFlags = 1 << 3;
pub const STYLE_FLAG_INVERSE: StyleFlags = 1 << 4;
pub const STYLE_FLAG_INVISIBLE: StyleFlags = 1 << 5;
pub const STYLE_FLAG_STRIKETHROUGH: StyleFlags = 1 << 6;
pub const STYLE_FLAG_OVERLINE: StyleFlags = 1 << 7;
pub const STYLE_UNDERLINE_MASK: StyleFlags = 0x7 << STYLE_UNDERLINE_SHIFT;

/// Initialize a "sized" FFI object.
#[macro_export]
macro_rules! sized {
    ($ty:ty) => {{
        let mut t = <$ty as ::std::default::Default>::default();
        t.size = ::std::mem::size_of::<$ty>();
        t
    }};
}

// Plain (id, generation) value; bindgen doesn't derive comparisons for it, but
// downstream event types (`HarvestEvent`) carry handles by value and compare.
impl PartialEq for bindings::BlockHandle {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.generation == other.generation
    }
}
impl Eq for bindings::BlockHandle {}
impl std::hash::Hash for bindings::BlockHandle {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.id.hash(state);
        self.generation.hash(state);
    }
}

impl<S> From<S> for bindings::String
where
    S: Deref<Target = str>,
{
    fn from(value: S) -> Self {
        Self {
            ptr: value.as_ptr(),
            len: value.len(),
        }
    }
}

impl bindings::String {
    /// # Safety
    ///
    /// The caller must uphold that the associated lifetime is valid
    /// with the given context behind the FFI string, and that it contains
    /// valid UTF-8 data.
    pub unsafe fn to_str<'a>(self) -> &'a str {
        // SAFETY: To be upheld by caller
        let slice = unsafe { std::slice::from_raw_parts(self.ptr, self.len) };
        unsafe { std::str::from_utf8_unchecked(slice) }
    }
}

#[cfg(test)]
mod tests {
    use std::ptr;

    use super::*;

    #[test]
    fn links_and_exercises_terminal_and_blockset_abi() {
        let mut raw = ptr::null_mut();
        let created = unsafe { ghostty_terminal_new(ptr::null(), &mut raw, 80, 24) };

        assert_eq!(created, Result::SUCCESS);
        assert!(!raw.is_null());

        let sample = b"hello libghostty\r\n";
        unsafe { ghostty_terminal_vt_write(raw, sample.as_ptr(), sample.len()) };

        let mut handle = BlockHandle::default();
        let finished = unsafe { ghostty_terminal_finish_block(raw, &mut handle) };

        assert_eq!(finished, Result::SUCCESS);
        assert!(handle.id >= 1);

        let count = unsafe { ghostty_terminal_block_count(raw) };

        assert_eq!(count, 1);

        unsafe { ghostty_terminal_free(raw) };
    }
}
