use std::os::raw::{c_char, c_void};

use libghostty_vt_sys::{
    ClipboardLocation as VtClipboardLocation, MimeReader as VtMimeReader, Paste as VtPaste,
    PasteSource as VtPasteSource, Result as VtResultCode, String as VtString,
    Terminal as VtTerminal, Writer as VtWriter, ghostty_paste_encode, ghostty_paste_is_safe,
    ghostty_terminal_paste, sized as vt_sized,
};

use crate::ghostty::error::VtError;

/// Result of pasting text through `ghostty_terminal_paste`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteOutcome {
    Written,
    Empty,
    RejectedUnsafe,
    Failed(VtError),
}

/// Returns `false` if `text` contains newlines or a bracketed-paste end marker
/// (`\x1b[201~`) that could inject commands into a shell.
pub fn is_paste_safe(text: &str) -> bool {
    unsafe { ghostty_paste_is_safe(text.as_ptr().cast::<c_char>(), text.len()) }
}

/// Encodes pasted text using `libghostty-vt` (sanitizing unsafe control bytes,
/// optionally wrapping in DEC mode 2004 bracketed paste sequences).
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    if text.is_empty() {
        return Vec::new();
    }

    let mut input = text.as_bytes().to_vec();
    let mut out = vec![0u8; input.len() + 32];
    let mut written = 0usize;

    let rc = unsafe {
        ghostty_paste_encode(
            input.as_mut_ptr().cast::<c_char>(),
            input.len(),
            bracketed,
            out.as_mut_ptr().cast::<c_char>(),
            out.len(),
            &mut written,
        )
    };

    match rc {
        VtResultCode::SUCCESS => {
            out.truncate(written);

            out
        }
        VtResultCode::OUT_OF_SPACE => {
            // `ghostty_paste_encode` mutates input in place; re-copy pristine bytes.
            let mut retry_input = text.as_bytes().to_vec();
            let mut larger = vec![0u8; written];
            let mut actual = 0usize;

            let rc2 = unsafe {
                ghostty_paste_encode(
                    retry_input.as_mut_ptr().cast::<c_char>(),
                    retry_input.len(),
                    bracketed,
                    larger.as_mut_ptr().cast::<c_char>(),
                    larger.len(),
                    &mut actual,
                )
            };

            if rc2 == VtResultCode::SUCCESS {
                larger.truncate(actual);

                larger
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

/// Pastes text directly into a live `VtTerminal` via `ghostty_terminal_paste`,
/// respecting mode 2004 bracketed paste and mode 5522 Kitty clipboard events.
/// Encoded bytes flow out through the terminal's `WRITE_PTY` callback.
pub(crate) fn paste_into_terminal(
    terminal: VtTerminal,
    text: &str,
    from_clipboard: bool,
    allow_unsafe: bool,
) -> PasteOutcome {
    if text.is_empty() {
        return PasteOutcome::Empty;
    }

    const MIME: &[u8] = b"text/plain;charset=utf-8";

    let mimes = [VtString {
        ptr: MIME.as_ptr(),
        len: MIME.len(),
    }];

    struct ReaderState<'a> {
        bytes: &'a [u8],
    }

    unsafe extern "C" fn read_plain_mime(
        userdata: *mut c_void,
        _mime: VtString,
        writer: VtWriter,
    ) -> bool {
        if userdata.is_null() {
            return false;
        }

        let Some(write_fn) = writer.write else {
            return false;
        };

        let state = unsafe { &*(userdata.cast::<ReaderState<'_>>()) };

        unsafe { write_fn(writer.userdata, state.bytes.as_ptr(), state.bytes.len()) }
    }

    let mut state = ReaderState {
        bytes: text.as_bytes(),
    };

    let mut paste = vt_sized!(VtPaste);

    paste.location = VtClipboardLocation::STANDARD;

    paste.source = if from_clipboard {
        VtPasteSource::CLIPBOARD
    } else {
        VtPasteSource::TEXT
    };

    paste.mimes = mimes.as_ptr();
    paste.mimes_len = mimes.len();

    paste.reader = VtMimeReader {
        read: Some(read_plain_mime),
        userdata: (&mut state as *mut ReaderState<'_>).cast::<c_void>(),
    };

    paste.allow_unsafe = allow_unsafe;

    let mut written = false;

    let rc = unsafe { ghostty_terminal_paste(terminal, &paste, &mut written) };

    match rc {
        VtResultCode::SUCCESS => {
            if written {
                PasteOutcome::Written
            } else {
                PasteOutcome::Empty
            }
        }
        VtResultCode::REJECTED => PasteOutcome::RejectedUnsafe,
        other => match VtError::from_code(other) {
            Ok(()) => PasteOutcome::Written,
            Err(error) => PasteOutcome::Failed(error),
        },
    }
}

/// Formats a shell snippet for "Send to Terminal" so it inserts into the prompt
/// safely without automatically executing (no trailing CR/LF).
pub fn format_shell_command_for_input(command: &str, bracketed_paste: bool) -> Vec<u8> {
    let trimmed = command.trim_matches(['\r', '\n']);

    if trimmed.is_empty() {
        return Vec::new();
    }

    if bracketed_paste {
        return encode_paste(trimmed, true);
    }

    // Without bracketed paste, collapse multiline shell commands into one line
    // so newlines do not prematurely execute partial lines.
    let mut joined = String::with_capacity(trimmed.len());
    let mut pending_continuation = false;

    for raw_line in trimmed.lines() {
        let line = raw_line.trim();

        if line.is_empty() {
            continue;
        }

        if !joined.is_empty() {
            if pending_continuation {
                joined.push(' ');
            } else {
                joined.push_str("; ");
            }
        }

        if let Some(stripped) = line.strip_suffix('\\') {
            joined.push_str(stripped.trim_end());

            pending_continuation = true;
        } else {
            joined.push_str(line);

            pending_continuation = false;
        }
    }

    encode_paste(&joined, false)
}
