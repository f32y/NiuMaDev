//! Self-managed Windows Thread Pool (Vista / Win7+ V3 `TP_POOL`) shared across GPUI and Tokio.
//!
//! Owns a dedicated Win32 `TP_POOL` isolated from the process default thread pool (used by
//! WebView2, WinRT, and OS components), providing configurable thread bounds, explicit stack
//! sizing, 3-tier callback priorities (`High` / `Normal` / `Low`), `LongFunction` (`RunsLong`)
//! hints for blocking work, and pool-bound timers (`CreateThreadpoolTimer`).

use std::ffi::c_void;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::time::Duration;

use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Threading::{
    CloseThreadpool, CloseThreadpoolTimer, CreateThreadpool, CreateThreadpoolTimer,
    PTP_CALLBACK_INSTANCE, PTP_POOL, PTP_TIMER, SetThreadpoolStackInformation,
    SetThreadpoolThreadMaximum, SetThreadpoolThreadMinimum, SetThreadpoolTimer,
    TP_CALLBACK_ENVIRON_V3, TP_CALLBACK_ENVIRON_V3_0, TP_CALLBACK_PRIORITY,
    TP_CALLBACK_PRIORITY_HIGH, TP_CALLBACK_PRIORITY_LOW, TP_CALLBACK_PRIORITY_NORMAL,
    TP_POOL_STACK_INFORMATION, TrySubmitThreadpoolCallback,
};

/// `TP_CALLBACK_ENVIRON_V3::u::s::LongFunction` bit (bit 0 in `winnt.h`).
const TP_CALLBACK_LONG_FUNCTION_FLAG: u32 = 1;

/// Scheduling priority mapped to Win32 `TP_CALLBACK_PRIORITY`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThreadPoolPriority {
    High,
    #[default]
    Normal,
    Low,
}

impl ThreadPoolPriority {
    const fn to_win32(self) -> TP_CALLBACK_PRIORITY {
        match self {
            Self::High => TP_CALLBACK_PRIORITY_HIGH,
            Self::Normal => TP_CALLBACK_PRIORITY_NORMAL,
            Self::Low => TP_CALLBACK_PRIORITY_LOW,
        }
    }
}

/// Configuration for [`WindowsThreadPool`].
#[derive(Clone, Copy, Debug)]
pub struct ThreadPoolConfig {
    /// Minimum warm threads maintained by the pool.
    pub min_threads: u32,
    /// Hard upper bound on OS threads created by this pool.
    pub max_threads: u32,
    /// Stack reserve size in bytes for threads created by this pool (`0` uses executable default).
    pub stack_reserve: usize,
    /// Initial stack commit size in bytes (`0` uses executable default).
    pub stack_commit: usize,
}

impl Default for ThreadPoolConfig {
    fn default() -> Self {
        Self {
            min_threads: 2,
            max_threads: 128,
            stack_reserve: 2 * 1024 * 1024,
            stack_commit: 64 * 1024,
        }
    }
}

/// Pointer-sized task that can be dispatched directly across the Win32 thread pool callback
/// boundary without an intermediate `Box` allocation.
pub trait RawPoolTask: Sized + Send + 'static {
    /// Consumes `self` into an opaque non-null pointer passed as `pv` to the Win32 callback.
    fn into_raw_ptr(self) -> NonNull<c_void>;

    /// Reconstructs `Self` from a pointer previously returned by [`Self::into_raw_ptr`].
    ///
    /// # Safety
    /// `ptr` must originate from [`Self::into_raw_ptr`] and must only be reconstructed once.
    unsafe fn from_raw_ptr(ptr: NonNull<c_void>) -> Self;

    /// Executes the task on a thread pool worker thread.
    fn run(self);
}

struct ClosurePoolTask<F>(Box<F>);

impl<F> RawPoolTask for ClosurePoolTask<F>
where
    F: FnOnce() + Send + 'static,
{
    fn into_raw_ptr(self) -> NonNull<c_void> {
        let raw = Box::into_raw(self.0).cast::<c_void>();
        // SAFETY: `Box::into_raw` always yields a non-null pointer.
        unsafe { NonNull::new_unchecked(raw) }
    }

    unsafe fn from_raw_ptr(ptr: NonNull<c_void>) -> Self {
        // SAFETY: `ptr` was created by `Box::into_raw` in `into_raw_ptr`.
        Self(unsafe { Box::from_raw(ptr.as_ptr().cast::<F>()) })
    }

    fn run(self) {
        (self.0)();
    }
}

/// Dedicated Win32 V3 thread pool (`TP_POOL`) shared across host subsystems.
pub struct WindowsThreadPool {
    pool: PTP_POOL,
    config: ThreadPoolConfig,
}

// SAFETY: Win32 `PTP_POOL` is thread-safe for concurrent callback submission and timer creation.
unsafe impl Send for WindowsThreadPool {}

unsafe impl Sync for WindowsThreadPool {}

impl WindowsThreadPool {
    /// Creates and configures a dedicated Win32 `TP_POOL`.
    pub fn new(config: ThreadPoolConfig) -> io::Result<Arc<Self>> {
        let pool = unsafe { CreateThreadpool(ptr::null()) };

        if pool == 0 {
            return Err(io::Error::last_os_error());
        }

        let this = Self { pool, config };

        // Configure stack sizes BEFORE `SetThreadpoolThreadMinimum`, since Win32 only applies
        // `SetThreadpoolStackInformation` to threads created after the call.
        if config.stack_reserve > 0 || config.stack_commit > 0 {
            let stack_info = TP_POOL_STACK_INFORMATION {
                StackReserve: config.stack_reserve,
                StackCommit: config.stack_commit,
            };
            let ok = unsafe { SetThreadpoolStackInformation(this.pool, &stack_info) };

            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
        }

        let max_threads = config.max_threads.max(config.min_threads).max(1);

        unsafe {
            SetThreadpoolThreadMaximum(this.pool, max_threads);
        }

        if config.min_threads > 0 {
            let ok = unsafe { SetThreadpoolThreadMinimum(this.pool, config.min_threads) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
        }

        Ok(Arc::new(this))
    }

    /// Returns the configuration used to initialize this pool.
    pub fn config(&self) -> ThreadPoolConfig {
        self.config
    }

    /// Submits a closure onto this thread pool with the given priority and `RunsLong` hint.
    pub fn submit<F>(&self, priority: ThreadPoolPriority, runs_long: bool, f: F) -> io::Result<()>
    where
        F: FnOnce() + Send + 'static,
    {
        self.submit_raw(priority, runs_long, ClosurePoolTask(Box::new(f)))
            .map_err(|(err, _task)| err)
    }

    /// Submits a [`RawPoolTask`] directly onto this thread pool without extra boxing.
    ///
    /// On failure, ownership of `task` is returned alongside the OS error so the caller can
    /// decide whether to drop or handle it.
    pub fn submit_raw<T: RawPoolTask>(
        &self,
        priority: ThreadPoolPriority,
        runs_long: bool,
        task: T,
    ) -> Result<(), (io::Error, T)> {
        let environ = self.callback_environ(priority, runs_long);
        let ptr = task.into_raw_ptr();

        let ok = unsafe {
            TrySubmitThreadpoolCallback(Some(work_trampoline::<T>), ptr.as_ptr(), &environ)
        };

        if ok == 0 {
            let err = io::Error::last_os_error();
            // SAFETY: Submission failed, so the kernel will never invoke `work_trampoline`.
            let task = unsafe { T::from_raw_ptr(ptr) };
            return Err((err, task));
        }

        Ok(())
    }

    /// Schedules a [`RawPoolTask`] to run on this thread pool after `duration`.
    pub fn submit_raw_after<T: RawPoolTask>(
        &self,
        duration: Duration,
        priority: ThreadPoolPriority,
        task: T,
    ) -> Result<(), (io::Error, T)> {
        let environ = self.callback_environ(priority, false);
        let ptr = task.into_raw_ptr();

        let timer =
            unsafe { CreateThreadpoolTimer(Some(timer_trampoline::<T>), ptr.as_ptr(), &environ) };

        if timer == 0 {
            let err = io::Error::last_os_error();
            // SAFETY: Timer creation failed, so the kernel will never invoke `timer_trampoline`.
            let task = unsafe { T::from_raw_ptr(ptr) };
            return Err((err, task));
        }

        // Negative FILETIME expresses a relative delay in 100ns ticks.
        let ticks = (duration.as_nanos() / 100).min(i64::MAX as u128) as i64;
        let due = (-ticks) as u64;
        let due_time = FILETIME {
            dwLowDateTime: due as u32,
            dwHighDateTime: (due >> 32) as u32,
        };

        unsafe {
            SetThreadpoolTimer(timer, &due_time, 0, 0);
        }

        Ok(())
    }

    #[inline]
    fn callback_environ(
        &self,
        priority: ThreadPoolPriority,
        runs_long: bool,
    ) -> TP_CALLBACK_ENVIRON_V3 {
        TP_CALLBACK_ENVIRON_V3 {
            Version: 3,
            Pool: self.pool,
            u: TP_CALLBACK_ENVIRON_V3_0 {
                Flags: if runs_long {
                    TP_CALLBACK_LONG_FUNCTION_FLAG
                } else {
                    0
                },
            },
            CallbackPriority: priority.to_win32(),
            Size: size_of::<TP_CALLBACK_ENVIRON_V3>() as u32,
            ..Default::default()
        }
    }
}

impl Drop for WindowsThreadPool {
    fn drop(&mut self) {
        // SAFETY: `self.pool` is a valid handle from `CreateThreadpool`. Win32 releases the pool
        // immediately if idle, or asynchronously after all outstanding callbacks complete.
        unsafe {
            CloseThreadpool(self.pool);
        }
    }
}

unsafe extern "system" fn work_trampoline<T: RawPoolTask>(
    _instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `context` was produced by `T::into_raw_ptr` and is non-null.
        let task = unsafe { T::from_raw_ptr(NonNull::new_unchecked(context)) };
        task.run();
    }));
}

unsafe extern "system" fn timer_trampoline<T: RawPoolTask>(
    _instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
    timer: PTP_TIMER,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `context` was produced by `T::into_raw_ptr` and is non-null.
        let task = unsafe { T::from_raw_ptr(NonNull::new_unchecked(context)) };
        task.run();
    }));

    // Always close the one-shot timer handle even if the task panicked.
    unsafe {
        CloseThreadpoolTimer(timer);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, mpsc};
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn submits_concurrent_tasks_and_runs_long_without_starvation() {
        let pool = WindowsThreadPool::new(ThreadPoolConfig {
            min_threads: 2,
            max_threads: 32,
            stack_reserve: 2 * 1024 * 1024,
            stack_commit: 64 * 1024,
        })
        .expect("create WindowsThreadPool");

        const COUNT: usize = 16;

        let barrier = Arc::new(Barrier::new(COUNT + 1));
        let done = Arc::new(AtomicUsize::new(0));

        for _ in 0..COUNT {
            let barrier = Arc::clone(&barrier);
            let done = Arc::clone(&done);

            pool.submit(ThreadPoolPriority::Low, true, move || {
                done.fetch_add(1, Ordering::SeqCst);
                barrier.wait();
            })
            .expect("submit blocking task");
        }

        // All 16 blocking tasks must run concurrently and reach the barrier.
        barrier.wait();
        assert_eq!(done.load(Ordering::SeqCst), COUNT);
    }

    #[test]
    fn timer_fires_on_custom_pool() {
        let pool = WindowsThreadPool::new(ThreadPoolConfig::default()).expect("create pool");
        let (tx, rx) = mpsc::channel();
        let started = Instant::now();

        pool.submit_raw_after(
            Duration::from_millis(30),
            ThreadPoolPriority::Normal,
            ClosurePoolTask(Box::new(move || {
                let _ = tx.send(Instant::now());
            })),
        )
        .map_err(|(err, _)| err)
        .expect("submit timer");

        let fired_at = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("timer should fire");
        assert!(fired_at.duration_since(started) >= Duration::from_millis(15));
    }

    #[test]
    fn panic_inside_callback_is_caught_and_pool_keeps_working() {
        let pool = WindowsThreadPool::new(ThreadPoolConfig::default()).expect("create pool");
        let (tx, rx) = mpsc::channel();

        pool.submit(ThreadPoolPriority::Normal, false, || {
            panic!("intentional test panic inside Win32 TP callback");
        })
        .expect("submit panicking task");

        pool.submit(ThreadPoolPriority::High, false, move || {
            let _ = tx.send(123usize);
        })
        .expect("submit follow-up task");

        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2))
                .expect("pool should remain healthy after panic"),
            123
        );
    }
}
