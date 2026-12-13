//! Windows single-instance mutex and Named Pipe IPC transport.

use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use std::{str, thread};

use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::net::windows::named_pipe::ServerOptions;
use tracing::warn;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::PCWSTR;

use crate::ipc::MAX_MESSAGE_BYTES;

const SINGLE_INSTANCE_MUTEX_NAME: &str = r"Local\NiuMaDev.SingleInstance";
const IPC_PIPE_NAME: &str = r"\\.\pipe\NiuMaDev.Ipc";
const SEND_TIMEOUT: Duration = Duration::from_secs(2);
const SEND_RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// Attempts to claim the Windows single-instance mutex for the lifetime of this process.
pub(crate) fn try_become_primary_instance() -> bool {
    static MUTEX_HANDLE: OnceLock<usize> = OnceLock::new();

    let wide = encode_wide(SINGLE_INSTANCE_MUTEX_NAME);

    // SAFETY: `wide` is NUL-terminated for the duration of `CreateMutexW`, and the returned handle
    // is either retained for the entire process lifetime or closed immediately on duplicate detection.
    unsafe {
        let Ok(handle) = CreateMutexW(None, true, PCWSTR(wide.as_ptr())) else {
            return true;
        };

        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);

            return false;
        }

        let _ = MUTEX_HANDLE.set(handle.0 as usize);

        true
    }
}

pub(crate) fn send_ipc_line(line: &str) -> io::Result<()> {
    send_line_to_pipe(IPC_PIPE_NAME, line, SEND_TIMEOUT)
}

pub(crate) async fn serve_ipc_lines(mut on_line: impl FnMut(String) + Send + 'static) {
    serve_named_pipe(IPC_PIPE_NAME.to_string(), &mut on_line).await;
}

fn encode_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

pub(crate) fn send_line_to_pipe(
    pipe_name: &str,
    message: &str,
    timeout: Duration,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;

    loop {
        match OpenOptions::new().write(true).open(pipe_name) {
            Ok(mut pipe) => return writeln!(pipe, "{message}"),
            Err(_) if Instant::now() < deadline => thread::sleep(SEND_RETRY_INTERVAL),
            Err(error) => return Err(error),
        }
    }
}

async fn serve_named_pipe(pipe_name: String, on_line: &mut impl FnMut(String)) {
    loop {
        // Each client gets a fresh pipe instance; senders retry briefly if no instance is waiting.
        let server = match ServerOptions::new()
            .access_outbound(false)
            .in_buffer_size(512)
            .out_buffer_size(512)
            .create(&pipe_name)
        {
            Ok(server) => server,
            Err(error) => {
                warn!(?error, "creating IPC named pipe failed; IPC disabled");

                return;
            }
        };

        if server.connect().await.is_err() {
            continue;
        }

        let Some(bytes) = read_pipe_message(server).await else {
            continue;
        };

        match parse_ipc_line(&bytes) {
            Ok(line) => on_line(line),
            Err(error) => warn!(error, "ignoring invalid IPC message"),
        }
    }
}

pub(crate) async fn read_pipe_message<R>(reader: R) -> Option<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    let mut limited = reader.take((MAX_MESSAGE_BYTES + 1) as u64);

    if limited.read_to_end(&mut bytes).await.is_err() {
        return None;
    }

    Some(bytes)
}

pub(crate) fn parse_ipc_line(bytes: &[u8]) -> Result<String, String> {
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err("IPC message exceeds 64 KiB".into());
    }

    let text = str::from_utf8(bytes).map_err(|_| "IPC message is not UTF-8")?;
    let trimmed = text.trim_end_matches(['\r', '\n', ' ', '\t']);

    if trimmed.is_empty() {
        return Err("IPC message is empty".into());
    }

    if trimmed.contains(['\r', '\n']) {
        return Err("IPC connection contains multiple messages".into());
    }

    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Duration;

    use tokio::net::windows::named_pipe::ServerOptions;
    use tokio::runtime::Builder;
    use uuid::Uuid;

    use super::{parse_ipc_line, read_pipe_message, send_line_to_pipe};

    #[test]
    fn windows_named_pipe_round_trips_ipc_line() {
        let pipe_name = format!(r"\\.\pipe\NiuMaDev.IpcTest.{}", Uuid::new_v4().simple());
        let ipc_line = "niumadev://open?path=C%3A%5CProjects%5CDemo".to_string();

        let rt = Builder::new_current_thread().enable_all().build().unwrap();

        let received = rt.block_on(async {
            let server = ServerOptions::new()
                .access_outbound(false)
                .in_buffer_size(512)
                .out_buffer_size(512)
                .create(&pipe_name)
                .unwrap();

            let pipe_for_client = pipe_name.clone();
            let line_for_client = ipc_line.clone();

            let sender = thread::spawn(move || {
                send_line_to_pipe(&pipe_for_client, &line_for_client, Duration::from_secs(2))
            });

            server.connect().await.unwrap();

            let bytes = read_pipe_message(server).await.unwrap();

            sender.join().unwrap().unwrap();

            parse_ipc_line(&bytes).unwrap()
        });

        assert_eq!(received, ipc_line);
    }
}
