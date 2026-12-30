pub use self::blocking::{
    BlockingHandle, BlockingJoinError, BlockingPool, BlockingRunnable,
    install_background_executor_blocking_pool, install_blocking_pool, run_blocking, spawn_blocking,
};
#[cfg(feature = "gpui")]
pub use self::gpui_bridge::{JoinError, Tokio, init, init_from_handle, init_with_runtime};

mod blocking;

#[cfg(feature = "gpui")]
mod gpui_bridge {
    pub use tokio::task::JoinError;

    use std::future::Future;

    use gpui::{App, AppContext, Global, ReadGlobal, Task};
    use tokio::runtime::{Builder, Handle, Runtime};

    /// Runs a cleanup closure on drop unless disarmed.
    struct Defer<F: FnOnce()>(Option<F>);

    impl<F: FnOnce()> Drop for Defer<F> {
        fn drop(&mut self) {
            if let Some(f) = self.0.take() {
                f();
            }
        }
    }

    fn defer<F: FnOnce()>(f: F) -> Defer<F> {
        Defer(Some(f))
    }

    /// Initializes the Tokio wrapper using a new Tokio runtime with 2 worker threads.
    ///
    /// If you need more threads (or access to the runtime outside of GPUI), you can create the runtime
    /// yourself and pass a Handle to `init_from_handle`.
    pub fn init(cx: &mut App) {
        let runtime = Builder::new_multi_thread()
            // Keep the Tokio worker and blocking pools bounded alongside GPUI's background executor.
            .worker_threads(2)
            .max_blocking_threads(32)
            .enable_all()
            .build()
            .expect("Failed to initialize Tokio");

        let handle = runtime.handle().clone();

        cx.set_global(GlobalTokio {
            owned_runtime: Some(runtime),
            handle,
        });
    }

    /// Initializes the Tokio wrapper using a caller-constructed owned [`Runtime`].
    ///
    /// `GlobalTokio` takes ownership of `runtime` and invokes `shutdown_background()` on drop.
    pub fn init_with_runtime(cx: &mut App, runtime: Runtime) {
        let handle = runtime.handle().clone();

        cx.set_global(GlobalTokio {
            owned_runtime: Some(runtime),
            handle,
        });
    }

    /// Initializes the Tokio wrapper using a Tokio runtime handle.
    pub fn init_from_handle(cx: &mut App, handle: Handle) {
        cx.set_global(GlobalTokio {
            owned_runtime: None,
            handle,
        });
    }

    struct GlobalTokio {
        owned_runtime: Option<Runtime>,
        handle: Handle,
    }

    impl Global for GlobalTokio {}

    impl Drop for GlobalTokio {
        fn drop(&mut self) {
            if let Some(runtime) = self.owned_runtime.take() {
                runtime.shutdown_background();
            }
        }
    }

    pub struct Tokio {}

    impl Tokio {
        /// Spawns the given future on Tokio's thread pool, and returns it via a GPUI task.
        /// Note that the Tokio task will be cancelled if the GPUI task is dropped.
        pub fn spawn<C, Fut, R>(cx: &C, f: Fut) -> Task<Result<R, JoinError>>
        where
            C: AppContext,
            Fut: Future<Output = R> + Send + 'static,
            R: Send + 'static,
        {
            cx.read_global(|tokio: &GlobalTokio, cx| {
                let join_handle = tokio.handle.spawn(f);
                let abort_handle = join_handle.abort_handle();

                let cancel = defer(move || {
                    abort_handle.abort();
                });

                cx.background_spawn(async move {
                    let result = join_handle.await;

                    drop(cancel);

                    result
                })
            })
        }

        /// Spawns the given future on Tokio's thread pool, and returns it via a GPUI task.
        /// Note that the Tokio task will be cancelled if the GPUI task is dropped.
        pub fn spawn_result<C, Fut, R>(cx: &C, f: Fut) -> Task<anyhow::Result<R>>
        where
            C: AppContext,
            Fut: Future<Output = anyhow::Result<R>> + Send + 'static,
            R: Send + 'static,
        {
            cx.read_global(|tokio: &GlobalTokio, cx| {
                let join_handle = tokio.handle.spawn(f);
                let abort_handle = join_handle.abort_handle();

                let cancel = defer(move || {
                    abort_handle.abort();
                });

                cx.background_spawn(async move {
                    let result = join_handle.await?;

                    drop(cancel);

                    result
                })
            })
        }

        pub fn handle(cx: &App) -> Handle {
            GlobalTokio::global(cx).handle.clone()
        }
    }
}
