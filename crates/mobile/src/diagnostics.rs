//! Bounded 256 KiB in-memory diagnostic log ring buffer with secret redaction.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::OnceLock;

use parking_lot::Mutex;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

const MAX_LOG_BYTES: usize = 256 * 1024;
const MAX_LINE_CHARS: usize = 512;

static RING: Mutex<LogRing> = Mutex::new(LogRing::new());
static INIT: OnceLock<()> = OnceLock::new();

struct LogRing {
    lines: VecDeque<String>,
    total_bytes: usize,
}

impl LogRing {
    const fn new() -> Self {
        Self {
            lines: VecDeque::new(),
            total_bytes: 0,
        }
    }

    fn push_lines(&mut self, lines: Vec<String>) {
        for line in lines {
            let bytes = line.len() + 1;

            self.total_bytes += bytes;

            self.lines.push_back(line);

            while self.total_bytes > MAX_LOG_BYTES {
                if let Some(dropped) = self.lines.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(dropped.len() + 1);
                } else {
                    break;
                }
            }
        }
    }

    fn snapshot(&self) -> String {
        let mut out = String::with_capacity(self.total_bytes);

        for (idx, line) in self.lines.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }

            out.push_str(line);
        }

        out
    }

    fn clear(&mut self) {
        self.lines.clear();

        self.total_bytes = 0;
    }
}

fn ring() -> &'static Mutex<LogRing> {
    &RING
}

fn sanitize_chunk_lines(chunk: &str) -> Vec<String> {
    chunk
        .lines()
        .map(|raw_line| {
            let redacted = redact_secrets(raw_line);

            redacted.chars().take(MAX_LINE_CHARS).collect()
        })
        .collect()
}

#[derive(Clone, Copy)]
struct RingMakeWriter;

struct RingWriter;

impl<'a> MakeWriter<'a> for RingMakeWriter {
    type Writer = RingWriter;

    fn make_writer(&'a self) -> Self::Writer {
        RingWriter
    }
}

impl Write for RingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        let lines = sanitize_chunk_lines(&text);

        if !lines.is_empty() {
            ring().lock().push_lines(lines);
        }

        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Installs the global tracing subscriber capturing `nmd_mobile` and `nmd_remote` logs.
pub(crate) fn init_mobile_logging() {
    INIT.get_or_init(|| {
        let filter = EnvFilter::new("warn,nmd_mobile=debug,nmd_remote=debug,nmd_remote_core=info");

        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(RingMakeWriter)
            .try_init();
    });
}

#[uniffi::export]
pub fn diagnostic_log() -> String {
    ring().lock().snapshot()
}

#[uniffi::export]
pub fn clear_diagnostic_log() {
    ring().lock().clear();
}

fn redact_secrets(input: &str) -> String {
    let mut out = input.to_string();

    for key in [
        "psk=",
        "rk=",
        "Bearer ",
        "keyBase64",
        "accessKey",
        "privateKey",
    ] {
        if let Some(pos) = out.find(key) {
            let prefix = &out[..pos + key.len()];

            out = format!("{prefix}[REDACTED]");
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_pairing_secrets_in_diagnostic_lines() {
        let line = "pairing uri nmd://pair?v=3&h=abcd&psk=supersecret&rk=tok123";
        let clean = redact_secrets(line);

        assert!(!clean.contains("supersecret"));
        assert!(!clean.contains("tok123"));
        assert!(clean.contains("[REDACTED]"));
    }

    #[test]
    fn captures_tracing_events_in_diagnostic_log() {
        init_mobile_logging();
        clear_diagnostic_log();

        tracing::info!("mobile diagnostic capture smoke test Bearer secret-token");

        let log = diagnostic_log();

        assert!(log.contains("mobile diagnostic capture smoke test"));
        assert!(!log.contains("secret-token"));
        assert!(log.contains("[REDACTED]"));
    }
}
