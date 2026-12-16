use std::{ptr, slice};

use libghostty_vt_sys::{
    Formatter as VtFormatter, FormatterExtras as VtFormatterExtras,
    FormatterFormat as VtFormatterFormat, FormatterOption as VtFormatterOption,
    Selection as VtSelection, Terminal as VtTerminal, ghostty_formatter_format_alloc,
    ghostty_formatter_free, ghostty_formatter_set, ghostty_formatter_terminal_new, ghostty_free,
};

use crate::ghostty::error::{VtError, VtResult};

pub(crate) fn format_terminal(
    terminal: VtTerminal,
    emit: VtFormatterFormat::Type,
    extras: VtFormatterExtras,
    selection: Option<&VtSelection>,
    unwrap: bool,
    trim: bool,
) -> VtResult<Vec<u8>> {
    let mut formatter: VtFormatter = ptr::null_mut();

    VtError::from_code(unsafe {
        ghostty_formatter_terminal_new(ptr::null(), &mut formatter, terminal)
    })?;

    let configure = || -> VtResult<()> {
        VtError::from_code(unsafe {
            ghostty_formatter_set(
                formatter,
                VtFormatterOption::EMIT,
                (&emit as *const VtFormatterFormat::Type).cast(),
            )
        })?;

        VtError::from_code(unsafe {
            ghostty_formatter_set(
                formatter,
                VtFormatterOption::UNWRAP,
                (&unwrap as *const bool).cast(),
            )
        })?;

        VtError::from_code(unsafe {
            ghostty_formatter_set(
                formatter,
                VtFormatterOption::TRIM,
                (&trim as *const bool).cast(),
            )
        })?;

        VtError::from_code(unsafe {
            ghostty_formatter_set(
                formatter,
                VtFormatterOption::EXTRAS,
                (&extras as *const VtFormatterExtras).cast(),
            )
        })?;

        if let Some(sel) = selection {
            VtError::from_code(unsafe {
                ghostty_formatter_set(
                    formatter,
                    VtFormatterOption::SELECTION,
                    (sel as *const VtSelection).cast(),
                )
            })?;
        }

        Ok(())
    };

    if let Err(err) = configure() {
        unsafe { ghostty_formatter_free(formatter) };

        return Err(err);
    }

    let mut out_ptr: *mut u8 = ptr::null_mut();
    let mut out_len: usize = 0;

    let res = VtError::from_code(unsafe {
        ghostty_formatter_format_alloc(formatter, ptr::null(), &mut out_ptr, &mut out_len)
    });

    let bytes = res.map(|()| {
        if out_ptr.is_null() || out_len == 0 {
            Vec::new()
        } else {
            unsafe { slice::from_raw_parts(out_ptr, out_len) }.to_vec()
        }
    });

    if !out_ptr.is_null() {
        unsafe { ghostty_free(ptr::null(), out_ptr, out_len) };
    }

    unsafe { ghostty_formatter_free(formatter) };

    bytes
}
