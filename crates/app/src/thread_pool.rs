//! Unified desktop thread pool adapters bridging `nmd_platform::thread_pool::WindowsThreadPool`
//! to Tokio (`BlockingExecutor`), GPUI (`BackgroundDispatcher`), and `gpui_tokio::BlockingPool`.

#![cfg(target_os = "windows")]

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use std::{io, mem, thread};

use gpui::{BackgroundDispatcher, Priority, RunnableVariant, execute_background_runnable};
use gpui_tokio::{BlockingPool, BlockingRunnable};
use nmd_platform::thread_pool::{
    RawPoolTask, ThreadPoolConfig, ThreadPoolPriority, WindowsThreadPool,
};
use tokio::runtime::{BlockingExecutor, BlockingTaskType, BlockingWork, Builder, Runtime};
use tracing::warn;

const TOKIO_WORKER_THREADS: usize = 2;

/// Creates the process-wide self-managed Windows Thread Pool shared by Tokio and GPUI.
pub(crate) fn create_unified_windows_thread_pool() -> io::Result<Arc<WindowsThreadPool>> {
    WindowsThreadPool::new(ThreadPoolConfig::default())
}

/// Builds the desktop Tokio runtime backed by `pool`.
///
/// - `BlockingTaskType::SchedulerWorker` runs on 2 dedicated named OS threads (`tokio-rt-worker-N`)
///   so permanent IOCP/Condvar event loops stay observable in profilers and never occupy TP slots.
/// - `BlockingTaskType::BlockInPlaceWorker` dispatches to `pool` at `Normal` + `runs_long = true`.
/// - `BlockingTaskType::Blocking` and `BlockingTaskType::BlockingIo` dispatch to `pool` at
///   `Low` + `runs_long = true`.
pub(crate) fn build_desktop_tokio_runtime(pool: Arc<WindowsThreadPool>) -> io::Result<Runtime> {
    Builder::new_multi_thread()
        .worker_threads(TOKIO_WORKER_THREADS)
        .blocking_executor(TokioThreadPoolExecutor::new(pool))
        .enable_all()
        .build()
}

/// Builds the GPUI `BackgroundDispatcher` adapter backed by `pool`.
pub(crate) fn create_gpui_background_dispatcher(
    pool: Arc<WindowsThreadPool>,
) -> Arc<dyn BackgroundDispatcher> {
    Arc::new(GpuiThreadPoolDispatcher { pool })
}

/// Builds the `gpui_tokio::BlockingPool` adapter backed by `pool` (`Low` + `runs_long = true`)
/// so `gpui_tokio::spawn_blocking` can also be invoked safely from non-Tokio threads (e.g. the
/// GPUI main thread) with zero extra boxing.
pub(crate) fn create_blocking_pool_adapter(pool: Arc<WindowsThreadPool>) -> Arc<dyn BlockingPool> {
    Arc::new(DirectWindowsBlockingPool { pool })
}

struct TokioThreadPoolExecutor {
    pool: Arc<WindowsThreadPool>,
    next_worker_id: AtomicUsize,
}

impl TokioThreadPoolExecutor {
    fn new(pool: Arc<WindowsThreadPool>) -> Self {
        Self {
            pool,
            next_worker_id: AtomicUsize::new(0),
        }
    }
}

impl BlockingExecutor for TokioThreadPoolExecutor {
    fn execute(&self, work: BlockingWork) -> io::Result<()> {
        match work.task_type() {
            BlockingTaskType::SchedulerWorker => {
                let id = self.next_worker_id.fetch_add(1, Ordering::Relaxed);
                thread::Builder::new()
                    .name(format!("tokio-rt-worker-{id}"))
                    .spawn(move || work.run())
                    .map(|_| ())
            }
            BlockingTaskType::BlockInPlaceWorker => {
                self.pool
                    .submit(ThreadPoolPriority::Normal, true, move || work.run())
            }
            BlockingTaskType::Blocking | BlockingTaskType::BlockingIo => {
                self.pool
                    .submit(ThreadPoolPriority::Low, true, move || work.run())
            }
            _ => self
                .pool
                .submit(ThreadPoolPriority::Low, true, move || work.run()),
        }
    }
}

struct GpuiRunnableTask(RunnableVariant);

impl RawPoolTask for GpuiRunnableTask {
    fn into_raw_ptr(self) -> NonNull<c_void> {
        self.0.into_raw().cast::<c_void>()
    }

    unsafe fn from_raw_ptr(ptr: NonNull<c_void>) -> Self {
        // SAFETY: `ptr` came from `RunnableVariant::into_raw`.
        Self(unsafe { RunnableVariant::from_raw(ptr.cast()) })
    }

    fn run(self) {
        execute_background_runnable(self.0);
    }
}

struct GpuiThreadPoolDispatcher {
    pool: Arc<WindowsThreadPool>,
}

impl BackgroundDispatcher for GpuiThreadPoolDispatcher {
    fn dispatch(&self, runnable: RunnableVariant, priority: Priority) {
        let tp_priority = match priority {
            Priority::RealtimeAudio => {
                panic!("RealtimeAudio priority should use spawn_realtime, not dispatch")
            }
            Priority::High => ThreadPoolPriority::High,
            Priority::Medium => ThreadPoolPriority::Normal,
            Priority::Low => ThreadPoolPriority::Low,
        };

        if let Err((error, task)) =
            self.pool
                .submit_raw(tp_priority, false, GpuiRunnableTask(runnable))
        {
            warn!(%error, "failed to submit GPUI background task to unified Windows thread pool");
            // Match GPUI's `WindowsDispatcher` behavior: dropping an unrun scheduled runnable
            // cancels its `async_task::Task` and can panic awaiters during shutdown.
            mem::forget(task);
        }
    }

    fn dispatch_after(
        &self,
        duration: Duration,
        runnable: RunnableVariant,
    ) -> Result<(), RunnableVariant> {
        self.pool
            .submit_raw_after(
                duration,
                ThreadPoolPriority::Normal,
                GpuiRunnableTask(runnable),
            )
            .map_err(|(error, task)| {
                warn!(%error, "failed to schedule GPUI timer on unified Windows thread pool");
                task.0
            })
    }
}

struct BlockingRunnableTask(BlockingRunnable);

impl RawPoolTask for BlockingRunnableTask {
    fn into_raw_ptr(self) -> NonNull<c_void> {
        self.0.into_raw().cast::<c_void>()
    }

    unsafe fn from_raw_ptr(ptr: NonNull<c_void>) -> Self {
        // SAFETY: `ptr` came from `BlockingRunnable::into_raw`.
        Self(unsafe { BlockingRunnable::from_raw(ptr.cast()) })
    }

    fn run(self) {
        self.0.run();
    }
}

struct DirectWindowsBlockingPool {
    pool: Arc<WindowsThreadPool>,
}

impl BlockingPool for DirectWindowsBlockingPool {
    fn spawn(&self, runnable: BlockingRunnable) {
        if let Err((error, task)) = self.pool.submit_raw(
            ThreadPoolPriority::Low,
            true,
            BlockingRunnableTask(runnable),
        ) {
            warn!(%error, "failed to submit blocking runnable to unified Windows thread pool");
            // Dropping `task` marks the `FallibleTask` as cancelled (`BlockingJoinError`).
            drop(task);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use tokio::runtime::Handle;
    use tokio::task;

    use super::*;

    #[test]
    fn desktop_tokio_runtime_uses_named_workers_and_unified_pool() {
        let pool = create_unified_windows_thread_pool().expect("create pool");
        let rt = build_desktop_tokio_runtime(Arc::clone(&pool)).expect("build runtime");

        let (worker_name, blocking_value, bip_value) = rt.block_on(async {
            let worker_name =
                tokio::spawn(async { thread::current().name().unwrap_or_default().to_owned() })
                    .await
                    .unwrap();

            let blocking_value = task::spawn_blocking(|| {
                assert!(Handle::try_current().is_ok());
                40 + 2
            })
            .await
            .unwrap();

            let bip_value = tokio::spawn(async { task::block_in_place(|| 99usize) })
                .await
                .unwrap();

            (worker_name, blocking_value, bip_value)
        });

        assert!(
            worker_name.starts_with("tokio-rt-worker-"),
            "unexpected async worker name: {worker_name}"
        );
        assert_eq!(blocking_value, 42);
        assert_eq!(bip_value, 99);

        // Also verify GPUI Platform -> WindowsDispatcher -> BackgroundDispatcher -> unified pool
        // end-to-end, including both background spawn and pool-bound timers.
        let dispatcher = create_gpui_background_dispatcher(Arc::clone(&pool));
        let platform = gpui_platform::current_platform_with_background_dispatcher(true, dispatcher);
        let bg = platform.background_executor();

        let (tx, rx) = mpsc::channel();
        bg.spawn_with_priority(Priority::High, async move {
            let _ = tx.send("from-unified-gpui-dispatcher");
        })
        .detach();

        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2))
                .expect("GPUI runnable should execute"),
            "from-unified-gpui-dispatcher"
        );

        let (timer_tx, timer_rx) = mpsc::channel();
        let bg_for_timer = bg.clone();

        bg.spawn(async move {
            bg_for_timer.timer(Duration::from_millis(20)).await;
            let _ = timer_tx.send(true);
        })
        .detach();

        assert!(
            timer_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("GPUI timer should fire on unified pool")
        );

        drop(rt);
    }
}
