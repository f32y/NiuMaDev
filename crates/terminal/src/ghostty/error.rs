use std::mem::MaybeUninit;
use std::{ptr, result};

use libghostty_vt_sys::Result as VtResultCode;
use thiserror::Error;

pub type VtResult<T> = result::Result<T, VtError>;

pub(super) const NULL_OUT_WRITTEN: *mut usize = ptr::null_mut();

#[inline]
pub(super) const fn uninit<T>() -> MaybeUninit<T> {
    MaybeUninit::uninit()
}

/// Calls a `ghostty_*_get(handle, key, *mut c_void)` FFI getter.
///
/// - `vt_get!(func, handle, key => T)` writes into fresh storage and returns `VtResult<T>`.
/// - `vt_get!(func, handle, key, &mut slot)` writes into an existing slot and returns `VtResult<()>`.
macro_rules! vt_get {
    ($func:path, $handle:expr, $key:expr => $ty:ty) => {{
        let mut out = $crate::ghostty::error::uninit::<$ty>();
        $crate::ghostty::error::VtError::from_code(unsafe {
            $func($handle, $key, out.as_mut_ptr().cast())
        })
        .map(|()| unsafe { out.assume_init() })
    }};
    ($func:path, $handle:expr, $key:expr, $slot:expr) => {{
        let ptr: *mut _ = $slot;
        $crate::ghostty::error::VtError::from_code(unsafe { $func($handle, $key, ptr.cast()) })
    }};
}

/// Calls a `ghostty_*_set(handle, key, *const c_void)` FFI setter with a reference to the value,
/// or a `{ key => &val, ... }` batch on the same handle.
macro_rules! vt_set {
    ($func:path, $handle:expr, { $( $key:expr => $val:expr ),+ $(,)? }) => {{
        let mut res: $crate::ghostty::error::VtResult<()> = Ok(());
        $(
            if res.is_ok() {
                res = vt_set!($func, $handle, $key, $val);
            }
        )+
        res
    }};
    ($func:path, $handle:expr, $key:expr, $val:expr) => {{
        let ptr: *const _ = $val;
        $crate::ghostty::error::VtError::from_code(unsafe { $func($handle, $key, ptr.cast()) })
    }};
}

/// Calls a `ghostty_*_get_multi(handle, count, keys, values, NULL)` FFI batch getter.
macro_rules! vt_get_multi {
    ($func:path, $handle:expr, $( $var:ident : $ty:ty = $key:expr ),+ $(,)?) => {{
        $( let mut $var = $crate::ghostty::error::uninit::<$ty>(); )+
        let keys = [ $( $key ),+ ];
        let mut vals = [ $( $var.as_mut_ptr().cast() ),+ ];
        $crate::ghostty::error::VtError::from_code(unsafe {
            $func(
                $handle,
                keys.len(),
                keys.as_ptr(),
                vals.as_mut_ptr(),
                $crate::ghostty::error::NULL_OUT_WRITTEN,
            )
        })
        .map(|()| unsafe { ( $( $var.assume_init() ),+ ) })
    }};
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum VtError {
    #[error("libghostty-vt allocation failed")]
    OutOfMemory,
    #[error("libghostty-vt received or returned an invalid value")]
    InvalidValue,
    #[error("buffer is too small for libghostty-vt output")]
    OutOfSpace,
    #[error("libghostty-vt value is absent")]
    NoValue,
    #[error("libghostty-vt I/O error")]
    IoError,
    #[error("libghostty-vt limit exceeded")]
    LimitExceeded,
    #[error("libghostty-vt rejected unsafe operation")]
    Rejected,
    #[error("unknown libghostty-vt result code {0}")]
    Unknown(i32),
}

impl VtError {
    pub(crate) fn from_code(code: VtResultCode::Type) -> VtResult<()> {
        match code {
            VtResultCode::SUCCESS => Ok(()),
            VtResultCode::OUT_OF_MEMORY => Err(Self::OutOfMemory),
            VtResultCode::INVALID_VALUE => Err(Self::InvalidValue),
            VtResultCode::OUT_OF_SPACE => Err(Self::OutOfSpace),
            VtResultCode::NO_VALUE => Err(Self::NoValue),
            VtResultCode::IO_ERROR => Err(Self::IoError),
            VtResultCode::LIMIT_EXCEEDED => Err(Self::LimitExceeded),
            VtResultCode::REJECTED => Err(Self::Rejected),
            other => Err(Self::Unknown(other)),
        }
    }

    /// Decode a query result where `NO_VALUE` indicates absence.
    pub(crate) fn optional(code: VtResultCode::Type) -> VtResult<bool> {
        match code {
            VtResultCode::NO_VALUE => Ok(false),
            other => Self::from_code(other).map(|()| true),
        }
    }
}
