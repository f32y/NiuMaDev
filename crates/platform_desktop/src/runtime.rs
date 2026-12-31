//! Desktop runtime bootstrap bridging OS thread pools, Tokio, `gpui_tokio`, and GPUI.

use std::io;

use gpui::{App, Application};
#[cfg(not(target_os = "windows"))]
use gpui_platform::application;
#[cfg(target_os = "windows")]
use gpui_platform::application_with_background_dispatcher;
#[cfg(any(target_os = "windows", target_os = "macos"))]
use tokio::runtime::Runtime;

#[cfg(any(target_os = "windows", target_os = "macos"))]
mod os_pool {
    use std::ffi::c_void;
    #[cfg(target_os = "windows")]
    use std::mem;
    use std::ptr::NonNull;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[cfg(target_os = "windows")]
    use std::time::Duration;
    use std::{io, thread};

    #[cfg(target_os = "windows")]
    use gpui::{BackgroundDispatcher, Priority, RunnableVariant, execute_background_runnable};
    use gpui_tokio::{BlockingPool, BlockingRunnable};
    #[cfg(target_os = "windows")]
    use nmd_platform::ntapi::NtApi;
    use nmd_platform::thread_pool::{OsThreadPool, RawPoolTask, ThreadPoolPriority};
    use tokio::runtime::{BlockingExecutor, BlockingTaskType, BlockingWork, Builder, Runtime};
    use tracing::warn;

    const TOKIO_WORKER_THREADS: usize = 2;

    #[cfg(target_os = "windows")]
    const DEFAULT_TP_STACK_RESERVE: usize = 2 * 1024 * 1024;

    #[cfg(target_os = "windows")]
    const DEFAULT_TP_STACK_COMMIT: usize = 64 * 1024;

    /// Configures the Windows process default thread pool stack size (2 MiB reserve, 64 KiB commit)
    /// via `TpSetDefaultPoolStackInformation` before subsystems spawn default-pool workers.
    #[cfg(target_os = "windows")]
    pub(super) fn configure_default_thread_pool_stack() -> io::Result<()> {
        NtApi::get().set_default_pool_stack_size(DEFAULT_TP_STACK_RESERVE, DEFAULT_TP_STACK_COMMIT)
    }

    /// Builds the desktop Tokio runtime backed by the OS-managed process thread pool (Windows
    /// default `TP_POOL` / macOS labeled GCD concurrent queues).
    ///
    /// - `BlockingTaskType::SchedulerWorker` runs on 2 dedicated named OS threads
    ///   (`tokio-rt-worker-N`) so permanent IOCP/kqueue event loops stay observable in profilers
    ///   and never occupy OS thread pool slots.
    /// - `BlockingTaskType::BlockInPlaceWorker` dispatches at `Normal` + `runs_long = true`.
    /// - `BlockingTaskType::Blocking` and `BlockingTaskType::BlockingIo` dispatch at
    ///   `Low` + `runs_long = true`.
    pub(super) fn build_desktop_tokio_runtime() -> io::Result<Runtime> {
        Builder::new_multi_thread()
            .worker_threads(TOKIO_WORKER_THREADS)
            .blocking_executor(TokioThreadPoolExecutor::new())
            .enable_all()
            .build()
    }

    /// Builds the GPUI `BackgroundDispatcher` adapter backed by the Windows process default pool.
    #[cfg(target_os = "windows")]
    pub(super) fn create_gpui_background_dispatcher() -> Arc<dyn BackgroundDispatcher> {
        Arc::new(GpuiThreadPoolDispatcher {
            pool: OsThreadPool::process_default(),
        })
    }

    /// Builds the `gpui_tokio::BlockingPool` adapter backed directly by the OS-managed process
    /// thread pool (`Low` + `runs_long = true`) so `gpui_tokio::spawn_blocking` works from startup
    /// onward (including from non-Tokio threads) with zero extra boxing.
    pub(super) fn create_blocking_pool_adapter() -> Arc<dyn BlockingPool> {
        Arc::new(DirectOsBlockingPool {
            pool: OsThreadPool::process_default(),
        })
    }

    struct TokioThreadPoolExecutor {
        pool: OsThreadPool,
        next_worker_id: AtomicUsize,
    }

    impl TokioThreadPoolExecutor {
        fn new() -> Self {
            Self {
                pool: OsThreadPool::process_default(),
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

    #[cfg(target_os = "windows")]
    struct GpuiRunnableTask(RunnableVariant);

    #[cfg(target_os = "windows")]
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

    #[cfg(target_os = "windows")]
    struct GpuiThreadPoolDispatcher {
        pool: OsThreadPool,
    }

    #[cfg(target_os = "windows")]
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

    struct DirectOsBlockingPool {
        pool: OsThreadPool,
    }

    impl BlockingPool for DirectOsBlockingPool {
        fn spawn(&self, runnable: BlockingRunnable) {
            if let Err((error, task)) = self.pool.submit_raw(
                ThreadPoolPriority::Low,
                true,
                BlockingRunnableTask(runnable),
            ) {
                warn!(%error, "failed to submit blocking runnable to OS default thread pool");
                // Dropping `task` marks the `FallibleTask` as cancelled (`BlockingJoinError`).
                drop(task);
            }
        }
    }
}

/// Applies early process-wide OS thread-pool tuning before subsystems spawn background work.
pub fn configure_process_runtime() -> io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        os_pool::configure_default_thread_pool_stack()
    }

    #[cfg(not(target_os = "windows"))]
    {
        Ok(())
    }
}

/// Deferred runtime initializer consumed inside `Application::run` to install `gpui_tokio` and
/// platform blocking-pool adapters on `App`.
pub struct DesktopRuntimeInit {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    tokio_runtime: Option<Runtime>,
}

impl DesktopRuntimeInit {
    /// Initializes `gpui_tokio` and platform blocking-pool adapters on `cx`.
    pub fn init_gpui_tokio(&mut self, cx: &mut App) {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            let runtime = self
                .tokio_runtime
                .take()
                .expect("desktop Tokio runtime already initialized");
            gpui_tokio::init_with_runtime(cx, runtime);
        }

        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            // On Linux GPUI uses a fixed-size background worker pool; leave core blocking tasks on
            // Tokio's bounded blocking pool so heavy filesystem scans cannot starve UI background work.
            gpui_tokio::init(cx);
        }
    }
}

/// Builds the platform `gpui::Application` together with its matching [`DesktopRuntimeInit`].
pub fn prepare_desktop_application() -> (Application, DesktopRuntimeInit) {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        gpui_tokio::install_blocking_pool(os_pool::create_blocking_pool_adapter());
        let runtime =
            os_pool::build_desktop_tokio_runtime().expect("Failed to initialize Tokio runtime");

        #[cfg(target_os = "windows")]
        let app =
            application_with_background_dispatcher(os_pool::create_gpui_background_dispatcher());
        #[cfg(target_os = "macos")]
        let app = application();

        (
            app,
            DesktopRuntimeInit {
                tokio_runtime: Some(runtime),
            },
        )
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        (application(), DesktopRuntimeInit {})
    }
}

#[cfg(all(test, any(target_os = "windows", target_os = "macos")))]
mod tests {
    #[cfg(target_os = "macos")]
    use std::ffi::{CStr, c_char, c_void};
    #[cfg(target_os = "macos")]
    use std::ptr;
    #[cfg(target_os = "windows")]
    use std::sync::mpsc;
    use std::thread;
    #[cfg(target_os = "windows")]
    use std::time::Duration;

    #[cfg(target_os = "windows")]
    use gpui::Priority;
    #[cfg(target_os = "windows")]
    use gpui_platform::current_platform_with_background_dispatcher;
    use tokio::runtime::Handle;
    use tokio::task;

    use super::{configure_process_runtime, os_pool};

    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        fn dispatch_queue_get_label(queue: *mut c_void) -> *const c_char;
    }

    #[cfg(target_os = "macos")]
    fn current_gcd_queue_label() -> String {
        let raw = unsafe { dispatch_queue_get_label(ptr::null_mut()) };

        if raw.is_null() {
            return String::new();
        }

        unsafe { CStr::from_ptr(raw) }
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn desktop_tokio_runtime_uses_named_workers_and_default_pool() {
        configure_process_runtime().expect("configure default TP stack");
        gpui_tokio::install_blocking_pool(os_pool::create_blocking_pool_adapter());
        let rt = os_pool::build_desktop_tokio_runtime().expect("build runtime");

        let (worker_name, blocking_value, bip_value, direct_blocking_value) = rt.block_on(async {
            let worker_name =
                tokio::spawn(async { thread::current().name().unwrap_or_default().to_owned() })
                    .await
                    .unwrap();

            let blocking_value = task::spawn_blocking(|| {
                assert!(Handle::try_current().is_ok());
                #[cfg(target_os = "macos")]
                assert_eq!(current_gcd_queue_label(), "com.niumadev.pool.utility");
                40 + 2
            })
            .await
            .unwrap();

            let bip_value = tokio::spawn(async { task::block_in_place(|| 99usize) })
                .await
                .unwrap();

            let direct_blocking_value = gpui_tokio::spawn_blocking(|| {
                #[cfg(target_os = "macos")]
                assert_eq!(current_gcd_queue_label(), "com.niumadev.pool.utility");
                7 * 6
            })
            .await
            .unwrap();

            (
                worker_name,
                blocking_value,
                bip_value,
                direct_blocking_value,
            )
        });

        assert!(
            worker_name.starts_with("tokio-rt-worker-"),
            "unexpected async worker name: {worker_name}"
        );
        assert_eq!(blocking_value, 42);
        assert_eq!(bip_value, 99);
        assert_eq!(direct_blocking_value, 42);

        #[cfg(target_os = "windows")]
        {
            let dispatcher = os_pool::create_gpui_background_dispatcher();
            let platform = current_platform_with_background_dispatcher(true, dispatcher);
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
        }

        drop(rt);
    }
}
