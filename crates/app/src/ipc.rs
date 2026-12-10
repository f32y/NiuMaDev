//! Single-instance coordination and Named Pipe IPC for forwarding shell-launch actions.

#[cfg(windows)]
use std::fs::OpenOptions;
use std::io;
#[cfg(windows)]
use std::io::Write as _;
#[cfg(windows)]
use std::str;
use std::sync::OnceLock;
#[cfg(windows)]
use std::thread;
#[cfg(windows)]
use std::time::{Duration, Instant};

use gpui::App;
#[cfg(windows)]
use gpui_tokio::Tokio;
use parking_lot::Mutex;
#[cfg(windows)]
use tokio::io::{AsyncRead, AsyncReadExt as _};
#[cfg(windows)]
use tokio::net::windows::named_pipe::ServerOptions;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
#[cfg(windows)]
use tracing::warn;
#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
#[cfg(windows)]
use windows::Win32::System::Threading::CreateMutexW;
#[cfg(windows)]
use windows::core::PCWSTR;

use crate::cli::CliAction;
#[cfg(windows)]
use crate::cli::{format_action_url, parse_action_url};

/// Upper bound on one incoming IPC line to keep untrusted local writes bounded.
#[cfg(windows)]
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;

#[cfg(windows)]
const SINGLE_INSTANCE_MUTEX_NAME: &str = r"Local\NiuMaDev.SingleInstance";

#[cfg(windows)]
const IPC_PIPE_NAME: &str = r"\\.\pipe\NiuMaDev.Ipc";

#[cfg(windows)]
const SEND_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(windows)]
const SEND_RETRY_INTERVAL: Duration = Duration::from_millis(50);

struct IpcChannelState {
    sender: Option<UnboundedSender<CliAction>>,
    pending: Vec<CliAction>,
}

fn channel_slot() -> &'static Mutex<IpcChannelState> {
    static CHANNEL: OnceLock<Mutex<IpcChannelState>> = OnceLock::new();

    CHANNEL.get_or_init(|| {
        Mutex::new(IpcChannelState {
            sender: None,
            pending: Vec::new(),
        })
    })
}

/// Enqueues a CLI action for the active desktop window, buffering it if the window has not
/// subscribed yet (such as during a cold start launched from Explorer).
pub fn enqueue_cli_action(action: CliAction) {
    let mut state = channel_slot().lock();

    if let Some(sender) = state.sender.as_ref()
        && sender.send(action.clone()).is_ok()
    {
        return;
    }

    state.sender = None;

    state.pending.push(action);
}

/// Subscribes the root view to incoming CLI/IPC actions and drains any actions queued during boot.
pub fn subscribe_cli_actions() -> UnboundedReceiver<CliAction> {
    let (sender, receiver) = unbounded_channel();

    let mut state = channel_slot().lock();

    for action in state.pending.drain(..) {
        let _ = sender.send(action);
    }

    state.sender = Some(sender);

    receiver
}

/// Attempts to claim the Windows single-instance mutex for the lifetime of this process.
///
/// Returns `true` when this process is the primary instance (or if mutex creation fails so launch
/// is not blocked), and `false` when another primary instance already holds the mutex.
#[cfg(windows)]
pub fn try_become_primary_instance() -> bool {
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

/// Always returns `true` on platforms without a Windows single-instance mutex.
#[cfg(not(windows))]
pub fn try_become_primary_instance() -> bool {
    true
}

/// Sends one action to the running primary instance over the Windows Named Pipe.
#[cfg(windows)]
pub fn forward_cli_action_to_primary(action: &CliAction) -> io::Result<()> {
    let line = format_action_url(action);

    send_line_to_pipe(IPC_PIPE_NAME, &line, SEND_TIMEOUT)
}

/// No-op on platforms without a Windows Named Pipe transport.
#[cfg(not(windows))]
pub fn forward_cli_action_to_primary(_action: &CliAction) -> io::Result<()> {
    Ok(())
}

/// Starts the background Windows Named Pipe server on the shared Tokio runtime.
#[cfg(windows)]
pub fn spawn_ipc_server(cx: &App) {
    Tokio::spawn(cx, serve_named_pipe(IPC_PIPE_NAME.to_string())).detach();
}

/// No-op on platforms without a Windows Named Pipe transport.
#[cfg(not(windows))]
pub fn spawn_ipc_server(_cx: &App) {}

#[cfg(windows)]
fn encode_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

#[cfg(windows)]
fn send_line_to_pipe(pipe_name: &str, message: &str, timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;

    loop {
        match OpenOptions::new().write(true).open(pipe_name) {
            Ok(mut pipe) => return writeln!(pipe, "{message}"),
            Err(_) if Instant::now() < deadline => thread::sleep(SEND_RETRY_INTERVAL),
            Err(error) => return Err(error),
        }
    }
}

#[cfg(windows)]
async fn serve_named_pipe(pipe_name: String) {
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

        match parse_ipc_message(&bytes) {
            Ok(action) => enqueue_cli_action(action),
            Err(error) => warn!(error, "ignoring invalid IPC message"),
        }
    }
}

#[cfg(windows)]
async fn read_pipe_message<R>(reader: R) -> Option<Vec<u8>>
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

#[cfg(windows)]
fn parse_ipc_message(bytes: &[u8]) -> Result<CliAction, String> {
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

    parse_action_url(trimmed)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    #[cfg(windows)]
    use std::thread;
    #[cfg(windows)]
    use std::time::Duration;

    #[cfg(windows)]
    use tokio::net::windows::named_pipe::ServerOptions;
    #[cfg(windows)]
    use tokio::runtime::Builder;
    #[cfg(windows)]
    use uuid::Uuid;

    use super::{enqueue_cli_action, subscribe_cli_actions};
    #[cfg(windows)]
    use super::{parse_ipc_message, read_pipe_message, send_line_to_pipe};
    use crate::cli::CliAction;
    #[cfg(windows)]
    use crate::cli::format_action_url;

    #[test]
    fn buffers_startup_actions_until_view_subscribes() {
        let target = CliAction::Open {
            path: PathBuf::from("startup-workspace"),
        };

        enqueue_cli_action(target.clone());

        let mut rx = subscribe_cli_actions();

        assert_eq!(rx.try_recv().ok(), Some(target));

        enqueue_cli_action(CliAction::Activate);

        assert_eq!(rx.try_recv().ok(), Some(CliAction::Activate));
    }

    #[cfg(windows)]
    #[test]
    fn windows_named_pipe_round_trips_cli_action() {
        let pipe_name = format!(r"\\.\pipe\NiuMaDev.IpcTest.{}", Uuid::new_v4().simple());

        let action = CliAction::Open {
            path: PathBuf::from(r"C:\Projects\Demo"),
        };

        let ipc_line = format_action_url(&action);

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

            parse_ipc_message(&bytes).unwrap()
        });

        assert_eq!(received, action);
    }
}
