//! Single-instance coordination and CLI action IPC channel backed by `nmd_platform::ipc`.

use std::io;
use std::sync::OnceLock;

use gpui::App;
use gpui_tokio::Tokio;
use parking_lot::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tracing::warn;

use crate::app_identity::APP_SINGLE_INSTANCE_SPEC;
use crate::cli::{CliAction, format_action_url, parse_action_url};

/// Attempts to claim the process-wide single-instance lock for NiuMaDev.
pub fn try_become_primary_instance() -> bool {
    nmd_platform::ipc::try_become_primary_instance(&APP_SINGLE_INSTANCE_SPEC)
}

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

/// Sends one action to the running primary instance over the platform IPC transport.
pub fn forward_cli_action_to_primary(action: &CliAction) -> io::Result<()> {
    let line = format_action_url(action);

    nmd_platform::ipc::send_ipc_line(&APP_SINGLE_INSTANCE_SPEC, &line)
}

/// Starts the background platform IPC server on the shared Tokio runtime.
pub fn spawn_ipc_server(cx: &App) {
    Tokio::spawn(
        cx,
        nmd_platform::ipc::serve_ipc_lines(
            APP_SINGLE_INSTANCE_SPEC,
            |line| match parse_action_url(&line) {
                Ok(action) => enqueue_cli_action(action),
                Err(error) => warn!(error, "ignoring invalid IPC message"),
            },
        ),
    )
    .detach();
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{enqueue_cli_action, subscribe_cli_actions};
    use crate::cli::CliAction;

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
}
