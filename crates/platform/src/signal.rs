//! Cross-platform process signal waiting for graceful shutdown and config reload.

use tokio::signal;

/// Waits until a termination signal arrives (`Ctrl-C` on all platforms, plus `SIGTERM` on Unix).
///
/// On Unix, invokes `on_reload` each time `SIGHUP` is received and continues waiting.
pub async fn wait_for_shutdown_or_reload<F>(mut on_reload: F)
where
    F: FnMut(),
{
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal as unix_signal};

        let mut sigterm = unix_signal(SignalKind::terminate()).expect("register SIGTERM");
        let mut sighup = unix_signal(SignalKind::hangup()).expect("register SIGHUP");

        loop {
            tokio::select! {
                _ = signal::ctrl_c() => break,
                _ = sigterm.recv() => break,
                _ = sighup.recv() => on_reload(),
            }
        }
    }

    #[cfg(not(unix))]
    {
        let _ = &mut on_reload;
        let _ = signal::ctrl_c().await;
    }
}
