//! Host-injectable blocking task pool with automatic fallback to Tokio's blocking pool.
//!
//! Desktop builds on Windows and macOS can install GPUI's `BackgroundExecutor` once at startup
//! (dispatching at `Priority::Low` onto OS-managed thread pools), while Linux, headless CLI tools,
//! mobile builds, and isolated unit tests automatically fall back to `tokio::task::spawn_blocking`.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use tokio::sync::oneshot;
use tokio::task::{self, JoinHandle};

/// Host-provided blocking execution pool (e.g. a GPUI `BackgroundExecutor` adapter).
pub trait BlockingPool: Send + Sync + 'static {
    fn spawn_boxed(&self, job: Box<dyn FnOnce() + Send + 'static>);
}

static GLOBAL_POOL: OnceLock<Arc<dyn BlockingPool>> = OnceLock::new();

/// Registers the process-wide blocking pool used by [`spawn_blocking`] and [`run_blocking`].
///
/// Subsequent calls are ignored once installed.
pub fn install_blocking_pool(pool: Arc<dyn BlockingPool>) {
    let _ = GLOBAL_POOL.set(pool);
}

/// Error returned when a blocking task panics or is cancelled before delivering its output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockingJoinError;

impl fmt::Display for BlockingJoinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("blocking task terminated before completing")
    }
}

impl Error for BlockingJoinError {}

/// Join handle for a task scheduled on the active blocking pool.
///
/// Implements `Future<Output = Result<T, BlockingJoinError>>` and `Unpin`, allowing direct
/// polling from custom state machines (such as ConPTY resize) as well as `.await`.
pub struct BlockingHandle<T> {
    inner: BlockingHandleInner<T>,
}

enum BlockingHandleInner<T> {
    Pool(oneshot::Receiver<T>),
    Tokio(JoinHandle<T>),
}

impl<T> Future for BlockingHandle<T> {
    type Output = Result<T, BlockingJoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match &mut self.inner {
            BlockingHandleInner::Pool(rx) => Pin::new(rx)
                .poll(cx)
                .map(|res| res.map_err(|_| BlockingJoinError)),
            BlockingHandleInner::Tokio(handle) => Pin::new(handle)
                .poll(cx)
                .map(|res| res.map_err(|_| BlockingJoinError)),
        }
    }
}

/// Spawns a blocking closure onto the installed [`BlockingPool`] or falls back to
/// `tokio::task::spawn_blocking`, returning a [`BlockingHandle`].
pub fn spawn_blocking<T, F>(f: F) -> BlockingHandle<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if let Some(pool) = GLOBAL_POOL.get() {
        let (tx, rx) = oneshot::channel();

        pool.spawn_boxed(Box::new(move || {
            let _ = tx.send(f());
        }));

        BlockingHandle {
            inner: BlockingHandleInner::Pool(rx),
        }
    } else {
        BlockingHandle {
            inner: BlockingHandleInner::Tokio(task::spawn_blocking(f)),
        }
    }
}

/// Runs a blocking closure on the active blocking pool and awaits its result.
pub async fn run_blocking<T, F>(f: F) -> Result<T, BlockingJoinError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    spawn_blocking(f).await
}
