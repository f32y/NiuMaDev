use std::{ptr, slice};

use libghostty_vt_sys::{
    Formatter as VtFormatter, FormatterFormat as VtFormatterFormat,
    FormatterTerminalExtra as VtFormatterTerminalExtra,
    FormatterTerminalOptions as VtFormatterTerminalOptions, Selection as VtSelection,
    Terminal as VtTerminal, ghostty_formatter_format_alloc, ghostty_formatter_free,
    ghostty_formatter_terminal_new, ghostty_free, sized as vt_sized,
};

use crate::ghostty::error::{VtError, VtResult};

pub(crate) fn format_terminal(
    terminal: VtTerminal,
    emit: VtFormatterFormat::Type,
    extra: VtFormatterTerminalExtra,
    selection: Option<&VtSelection>,
    unwrap: bool,
    trim: bool,
) -> VtResult<Vec<u8>> {
    let mut opts = vt_sized!(VtFormatterTerminalOptions);

    opts.emit = emit;
    opts.unwrap = unwrap;
    opts.trim = trim;
    opts.extra = extra;

    opts.selection = selection
        .map(|sel| sel as *const VtSelection)
        .unwrap_or(ptr::null());

    let mut formatter: VtFormatter = ptr::null_mut();

    VtError::from_code(unsafe {
        ghostty_formatter_terminal_new(ptr::null(), &mut formatter, terminal, opts)
    })?;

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
