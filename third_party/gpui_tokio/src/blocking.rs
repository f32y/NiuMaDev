//! Host-injectable blocking task pool with automatic fallback to Tokio's blocking pool.
//!
//! Desktop builds on Windows and macOS can install GPUI's `BackgroundExecutor` once at startup
//! (dispatching at `Priority::Low` onto OS-managed thread pools with a single `async-task`
//! allocation and Tokio-style `AutoBox` overflow protection), while Linux, headless CLI tools,
//! mobile builds, and isolated unit tests automatically fall back to `tokio::task::spawn_blocking`.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, Location, catch_unwind};
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use async_task::{FallibleTask, Runnable};
use gpui_scheduler::{BackgroundExecutor, Instant, Priority, RunnableMeta, Scheduler, SpawnTime};
use tokio::task::{self, JoinHandle};

/// Threshold matching Tokio's `BOX_FUTURE_THRESHOLD`: prevents stack overflow when moving
/// unusually large closures into the task cell, while keeping typical closures inline inside
/// the single `async-task` heap allocation.
const BOX_CLOSURE_THRESHOLD: usize = if cfg!(debug_assertions) { 2048 } else { 16384 };

/// Decides at compile time whether a closure of type `F` should be boxed before turning it into
/// a task, based on [`BOX_CLOSURE_THRESHOLD`].
///
/// Using an associated constant instead of a runtime `size_of::<F>()` branch allows Rust's
/// monomorphization collector to prune the untaken branch so only one task harness is generated
/// per closure type.
struct AutoBox<F>(PhantomData<F>);

impl<F> AutoBox<F> {
    const SHOULD_BOX: bool = size_of::<F>() > BOX_CLOSURE_THRESHOLD;
}

/// Type-erased, single-allocation blocking task submitted to a [`BlockingPool`].
#[derive(Debug)]
pub struct BlockingRunnable(Runnable<RunnableMeta>);

impl BlockingRunnable {
    /// Wraps an `async-task` runnable into a [`BlockingRunnable`].
    pub fn from_runnable(runnable: Runnable<RunnableMeta>) -> Self {
        Self(runnable)
    }

    /// Converts this runnable into a raw pointer suitable for FFI/thread-pool callbacks.
    pub fn into_raw(self) -> NonNull<()> {
        self.0.into_raw()
    }

    /// Reconstructs a [`BlockingRunnable`] from a raw pointer returned by [`Self::into_raw`].
    ///
    /// # Safety
    /// `ptr` must originate from [`Self::into_raw`] and must only be reconstructed once.
    pub unsafe fn from_raw(ptr: NonNull<()>) -> Self {
        // SAFETY: `ptr` was produced by `Runnable::into_raw` in `BlockingRunnable::into_raw`.
        Self(unsafe { Runnable::from_raw(ptr) })
    }

    /// Executes the blocking closure and delivers its output to the paired [`BlockingHandle`].
    pub fn run(self) {
        let _ = self.0.run();
    }

    /// Unwraps the underlying `async-task` runnable for direct submission to a
    /// [`gpui_scheduler::Scheduler`].
    pub fn into_runnable(self) -> Runnable<RunnableMeta> {
        self.0
    }

    /// Returns the spawn metadata attached to this runnable.
    pub fn metadata(&self) -> &RunnableMeta {
        self.0.metadata()
    }
}

/// Host-provided blocking execution pool (e.g. a GPUI [`BackgroundExecutor`] adapter).
pub trait BlockingPool: Send + Sync + 'static {
    fn spawn(&self, runnable: BlockingRunnable);
}

struct SchedulerBlockingPool {
    scheduler: Arc<dyn Scheduler>,
    priority: Priority,
}

impl BlockingPool for SchedulerBlockingPool {
    fn spawn(&self, runnable: BlockingRunnable) {
        self.scheduler
            .schedule_background_with_priority(runnable.into_runnable(), self.priority);
    }
}

static GLOBAL_POOL: OnceLock<Arc<dyn BlockingPool>> = OnceLock::new();

/// Registers the process-wide blocking pool used by [`spawn_blocking`] and [`run_blocking`].
///
/// Subsequent calls are ignored once installed.
pub fn install_blocking_pool(pool: Arc<dyn BlockingPool>) {
    let _ = GLOBAL_POOL.set(pool);
}

/// Registers a GPUI [`BackgroundExecutor`] as the process-wide blocking pool, scheduling tasks
/// directly onto its underlying [`Scheduler`] at `priority` without intermediate boxing or
/// channel allocations.
///
/// Subsequent calls are ignored once installed.
pub fn install_background_executor_blocking_pool(executor: BackgroundExecutor, priority: Priority) {
    install_blocking_pool(Arc::new(SchedulerBlockingPool {
        scheduler: executor.scheduler().clone(),
        priority,
    }));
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

/// Adapts a one-shot blocking closure into a `Future` that completes in a single poll, catching
/// panics so they convert to [`BlockingJoinError`] instead of unwinding across OS threadpool
/// FFI callbacks.
struct BlockingFuture<F>(Option<F>);

impl<F> Unpin for BlockingFuture<F> {}

impl<F, T> Future for BlockingFuture<F>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    type Output = Option<T>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        let f = self
            .0
            .take()
            .expect("blocking task future polled more than once");

        Poll::Ready(catch_unwind(AssertUnwindSafe(f)).ok())
    }
}

/// Join handle for a task scheduled on the active blocking pool.
///
/// Implements `Future<Output = Result<T, BlockingJoinError>>` and `Unpin`, allowing direct
/// polling from custom state machines (such as ConPTY resize) as well as `.await`.
pub struct BlockingHandle<T> {
    inner: BlockingHandleInner<T>,
}

enum BlockingHandleInner<T> {
    Pool(Option<FallibleTask<Option<T>, RunnableMeta>>),
    Tokio(JoinHandle<T>),
}

impl<T> Drop for BlockingHandle<T> {
    fn drop(&mut self) {
        // Preserve Tokio `JoinHandle` detach-on-drop semantics so dropping an unawaited handle
        // allows already-scheduled blocking work to run to completion.
        if let BlockingHandleInner::Pool(task_slot) = &mut self.inner
            && let Some(task) = task_slot.take()
        {
            task.detach();
        }
    }
}

impl<T> Future for BlockingHandle<T> {
    type Output = Result<T, BlockingJoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match &mut self.inner {
            BlockingHandleInner::Pool(task_slot) => {
                let task = task_slot
                    .as_mut()
                    .expect("BlockingHandle polled after completion");

                match Pin::new(task).poll(cx) {
                    Poll::Ready(result) => {
                        if let Some(completed) = task_slot.take() {
                            completed.detach();
                        }

                        Poll::Ready(result.flatten().ok_or(BlockingJoinError))
                    }
                    Poll::Pending => Poll::Pending,
                }
            }
            BlockingHandleInner::Tokio(handle) => Pin::new(handle)
                .poll(cx)
                .map(|res| res.map_err(|_| BlockingJoinError)),
        }
    }
}

fn spawn_on_pool_at<T, F>(
    pool: &dyn BlockingPool,
    f: F,
    location: &'static Location<'static>,
) -> BlockingHandle<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if AutoBox::<F>::SHOULD_BOX {
        spawn_on_pool_inner(pool, Box::new(f), location)
    } else {
        spawn_on_pool_inner(pool, f, location)
    }
}

fn spawn_on_pool_inner<T, F>(
    pool: &dyn BlockingPool,
    f: F,
    location: &'static Location<'static>,
) -> BlockingHandle<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let meta = RunnableMeta {
        location,
        spawned: SpawnTime(Instant::now()),
    };

    let (runnable, task) = async_task::Builder::new()
        .metadata(meta)
        .spawn(move |_| BlockingFuture(Some(f)), |_runnable| {});

    pool.spawn(BlockingRunnable(runnable));

    BlockingHandle {
        inner: BlockingHandleInner::Pool(Some(task.fallible())),
    }
}

#[track_caller]
fn spawn_blocking_at<T, F>(f: F, location: &'static Location<'static>) -> BlockingHandle<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if let Some(pool) = GLOBAL_POOL.get() {
        spawn_on_pool_at(pool.as_ref(), f, location)
    } else {
        BlockingHandle {
            inner: BlockingHandleInner::Tokio(task::spawn_blocking(f)),
        }
    }
}

/// Spawns a blocking closure onto the installed [`BlockingPool`] or falls back to
/// `tokio::task::spawn_blocking`, returning a [`BlockingHandle`].
#[track_caller]
pub fn spawn_blocking<T, F>(f: F) -> BlockingHandle<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    spawn_blocking_at(f, Location::caller())
}

/// Runs a blocking closure on the active blocking pool and awaits its result.
#[track_caller]
pub fn run_blocking<T, F>(
    f: F,
) -> impl Future<Output = Result<T, BlockingJoinError>> + Send + 'static
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let location = Location::caller();

    async move { spawn_blocking_at(f, location).await }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    use gpui_scheduler::{BackgroundExecutor, Priority, TestScheduler};
    use parking_lot::Mutex;

    use super::*;

    struct QueuePool {
        jobs: Mutex<Vec<BlockingRunnable>>,
    }

    impl QueuePool {
        fn new() -> Self {
            Self {
                jobs: Mutex::new(Vec::new()),
            }
        }

        fn pop(&self) -> Option<BlockingRunnable> {
            self.jobs.lock().pop()
        }
    }

    impl BlockingPool for QueuePool {
        fn spawn(&self, runnable: BlockingRunnable) {
            self.jobs.lock().push(runnable);
        }
    }

    struct DropPool;

    impl BlockingPool for DropPool {
        fn spawn(&self, runnable: BlockingRunnable) {
            drop(runnable);
        }
    }

    fn should_box<F>(_: &F) -> bool {
        AutoBox::<F>::SHOULD_BOX
    }

    #[track_caller]
    fn spawn_on_pool<T, F>(pool: &dyn BlockingPool, f: F) -> BlockingHandle<T>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        spawn_on_pool_at(pool, f, Location::caller())
    }

    #[test]
    fn blocking_handle_is_unpin_and_send() {
        fn assert_unpin_send<T: Unpin + Send>() {}

        assert_unpin_send::<BlockingHandle<String>>();
        assert_unpin_send::<BlockingRunnable>();
    }

    #[tokio::test]
    async fn inline_closure_runs_on_pool_and_tracks_caller_location() {
        let pool = QueuePool::new();
        let closure = move || 40 + 2;

        assert!(!should_box(&closure));

        let expected_line = line!() + 1;
        let handle = spawn_on_pool(&pool, closure);
        let runnable = pool.pop().expect("runnable should be queued");

        assert_eq!(runnable.metadata().location.line(), expected_line);

        runnable.run();

        assert_eq!(handle.await, Ok(42));
    }

    #[tokio::test]
    async fn large_closure_triggers_autobox_and_returns_value() {
        let pool = QueuePool::new();
        let payload = [7u8; BOX_CLOSURE_THRESHOLD + 64];
        let closure = move || payload.iter().map(|&b| b as usize).sum::<usize>();

        assert!(should_box(&closure));

        let handle = spawn_on_pool(&pool, closure);
        let runnable = pool.pop().expect("runnable should be queued");

        runnable.run();

        assert_eq!(handle.await, Ok(7 * (BOX_CLOSURE_THRESHOLD + 64)));
    }

    #[tokio::test]
    async fn handle_wakes_awaiter_when_completed_from_worker_thread() {
        struct ThreadPool;

        impl BlockingPool for ThreadPool {
            fn spawn(&self, runnable: BlockingRunnable) {
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(10));

                    runnable.run();
                });
            }
        }

        let value = spawn_on_pool(&ThreadPool, || "from worker thread").await;

        assert_eq!(value, Ok("from worker thread"));
    }

    #[tokio::test]
    async fn panicking_closure_returns_join_error_without_unwinding() {
        let pool = QueuePool::new();

        let handle = spawn_on_pool(&pool, || -> usize {
            panic!("intentional blocking task panic");
        });

        let runnable = pool.pop().expect("runnable should be queued");

        runnable.run();

        assert_eq!(handle.await, Err(BlockingJoinError));
    }

    #[tokio::test]
    async fn dropped_runnable_resolves_to_join_error_and_drops_captures() {
        struct DropFlag(Arc<AtomicBool>);

        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let flag = DropFlag(dropped.clone());

        let handle = spawn_on_pool(&DropPool, move || {
            let _keep = flag;

            123
        });

        assert!(dropped.load(Ordering::SeqCst));
        assert_eq!(handle.await, Err(BlockingJoinError));
    }

    #[test]
    fn dropping_handle_early_detaches_scheduled_task() {
        let pool = QueuePool::new();
        let ran = Arc::new(AtomicBool::new(false));
        let ran_clone = ran.clone();

        let handle = spawn_on_pool(&pool, move || {
            ran_clone.store(true, Ordering::SeqCst);

            99
        });

        drop(handle);

        let runnable = pool.pop().expect("runnable should still be queued");

        runnable.run();

        assert!(ran.load(Ordering::SeqCst));
    }

    #[test]
    fn scheduler_blocking_pool_runs_on_gpui_test_scheduler() {
        let result = TestScheduler::once(async |scheduler| {
            let executor = BackgroundExecutor::new(scheduler);

            let pool = SchedulerBlockingPool {
                scheduler: executor.scheduler().clone(),
                priority: Priority::Low,
            };

            spawn_on_pool(&pool, || "from gpui scheduler").await
        });

        assert_eq!(result, Ok("from gpui scheduler"));
    }
}
