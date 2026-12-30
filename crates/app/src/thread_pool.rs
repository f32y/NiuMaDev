//! Desktop thread pool adapters bridging the Windows process default thread pool
//! (`nmd_platform::thread_pool::WindowsThreadPool`) to Tokio (`BlockingExecutor`), GPUI
//! (`BackgroundDispatcher`), and `gpui_tokio::BlockingPool`.

#![cfg(target_os = "windows")]

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use std::{io, mem, thread};

use gpui::{BackgroundDispatcher, Priority, RunnableVariant, execute_background_runnable};
use gpui_tokio::{BlockingPool, BlockingRunnable};
use nmd_platform::ntapi::NtApi;
use nmd_platform::thread_pool::{RawPoolTask, ThreadPoolPriority, WindowsThreadPool};
use tokio::runtime::{BlockingExecutor, BlockingTaskType, BlockingWork, Builder, Runtime};
use tracing::warn;

const TOKIO_WORKER_THREADS: usize = 2;

const DEFAULT_TP_STACK_RESERVE: usize = 2 * 1024 * 1024;
const DEFAULT_TP_STACK_COMMIT: usize = 64 * 1024;

/// Configures the Windows process default thread pool stack size (2 MiB reserve, 64 KiB commit)
/// via `TpSetDefaultPoolStackInformation` before subsystems spawn default-pool workers.
pub(crate) fn configure_default_thread_pool_stack() -> io::Result<()> {
    NtApi::get().set_default_pool_stack_size(DEFAULT_TP_STACK_RESERVE, DEFAULT_TP_STACK_COMMIT)
}

/// Builds the desktop Tokio runtime backed by the Windows process default thread pool.
///
/// - `BlockingTaskType::SchedulerWorker` runs on 2 dedicated named OS threads (`tokio-rt-worker-N`)
///   so permanent IOCP/Condvar event loops stay observable in profilers and never occupy TP slots.
/// - `BlockingTaskType::BlockInPlaceWorker` dispatches at `Normal` + `runs_long = true`.
/// - `BlockingTaskType::Blocking` and `BlockingTaskType::BlockingIo` dispatch at
///   `Low` + `runs_long = true`.
pub(crate) fn build_desktop_tokio_runtime() -> io::Result<Runtime> {
    Builder::new_multi_thread()
        .worker_threads(TOKIO_WORKER_THREADS)
        .blocking_executor(TokioThreadPoolExecutor::new())
        .enable_all()
        .build()
}

/// Builds the GPUI `BackgroundDispatcher` adapter backed by the Windows process default pool.
pub(crate) fn create_gpui_background_dispatcher() -> Arc<dyn BackgroundDispatcher> {
    Arc::new(GpuiThreadPoolDispatcher {
        pool: WindowsThreadPool::process_default(),
    })
}

/// Builds the `gpui_tokio::BlockingPool` adapter backed by the Windows process default pool
/// (`Low` + `runs_long = true`) so `gpui_tokio::spawn_blocking` can also be invoked safely from
/// non-Tokio threads (e.g. the GPUI main thread) with zero extra boxing.
pub(crate) fn create_blocking_pool_adapter() -> Arc<dyn BlockingPool> {
    Arc::new(DirectWindowsBlockingPool {
        pool: WindowsThreadPool::process_default(),
    })
}

struct TokioThreadPoolExecutor {
    pool: WindowsThreadPool,
    next_worker_id: AtomicUsize,
}

impl TokioThreadPoolExecutor {
    fn new() -> Self {
        Self {
            pool: WindowsThreadPool::process_default(),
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
    pool: WindowsThreadPool,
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
            warn!(%error, "failed to submit GPUI background task to Windows default thread pool");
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
                warn!(%error, "failed to schedule GPUI timer on Windows default thread pool");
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
    pool: WindowsThreadPool,
}

impl BlockingPool for DirectWindowsBlockingPool {
    fn spawn(&self, runnable: BlockingRunnable) {
        if let Err((error, task)) = self.pool.submit_raw(
            ThreadPoolPriority::Low,
            true,
            BlockingRunnableTask(runnable),
        ) {
            warn!(%error, "failed to submit blocking runnable to Windows default thread pool");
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
    fn desktop_tokio_runtime_uses_named_workers_and_default_pool() {
        configure_default_thread_pool_stack().expect("configure default TP stack");
        let rt = build_desktop_tokio_runtime().expect("build runtime");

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

        // Also verify GPUI Platform -> WindowsDispatcher -> BackgroundDispatcher -> default pool
        // end-to-end, including both background spawn and V3 timers.
        let dispatcher = create_gpui_background_dispatcher();
        let platform = gpui_platform::current_platform_with_background_dispatcher(true, dispatcher);
        let bg = platform.background_executor();

        let (tx, rx) = mpsc::channel();
        bg.spawn_with_priority(Priority::High, async move {
            let _ = tx.send("from-default-gpui-dispatcher");
        })
        .detach();

        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2))
                .expect("GPUI runnable should execute"),
            "from-default-gpui-dispatcher"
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
                .expect("GPUI timer should fire on default pool")
        );

        drop(rt);
    }
}
