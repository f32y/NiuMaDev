//! Windows process default thread pool (Vista / Win7+ V3 `TP_POOL`) adapter shared across
//! GPUI, Tokio, logging, and notifications.
//!
//! Submits work and timers directly onto the Windows process default thread pool (`Pool == NULL`)
//! without creating an additional `TP_POOL`, while preserving 3-tier callback priorities
//! (`High` / `Normal` / `Low`), `LongFunction` (`RunsLong`) hints for blocking work, V3 timers
//! (`CreateThreadpoolTimer`), and FFI panic catching.

use std::ffi::c_void;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::time::Duration;

use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Threading::{
    CloseThreadpoolTimer, CreateThreadpoolTimer, PTP_CALLBACK_INSTANCE, PTP_TIMER,
    SetThreadpoolTimer, TP_CALLBACK_ENVIRON_V3, TP_CALLBACK_ENVIRON_V3_0, TP_CALLBACK_PRIORITY,
    TP_CALLBACK_PRIORITY_HIGH, TP_CALLBACK_PRIORITY_LOW, TP_CALLBACK_PRIORITY_NORMAL,
    TrySubmitThreadpoolCallback,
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

/// Zero-sized handle targeting the Windows process default thread pool (`TP_POOL == NULL`).
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsThreadPool;

impl WindowsThreadPool {
    /// Returns a handle targeting the Windows process default thread pool.
    pub const fn process_default() -> Self {
        Self
    }

    /// Submits a closure onto the Windows process default thread pool with the given priority and
    /// `RunsLong` hint.
    pub fn submit<F>(&self, priority: ThreadPoolPriority, runs_long: bool, f: F) -> io::Result<()>
    where
        F: FnOnce() + Send + 'static,
    {
        self.submit_raw(priority, runs_long, ClosurePoolTask(Box::new(f)))
            .map_err(|(err, _task)| err)
    }

    /// Submits a [`RawPoolTask`] directly onto the Windows process default thread pool without
    /// extra boxing.
    ///
    /// On failure, ownership of `task` is returned alongside the OS error so the caller can
    /// decide whether to drop or handle it.
    pub fn submit_raw<T: RawPoolTask>(
        &self,
        priority: ThreadPoolPriority,
        runs_long: bool,
        task: T,
    ) -> Result<(), (io::Error, T)> {
        let environ = callback_environ(priority, runs_long);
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

    /// Schedules a [`RawPoolTask`] to run on the Windows process default thread pool after
    /// `duration`.
    pub fn submit_raw_after<T: RawPoolTask>(
        &self,
        duration: Duration,
        priority: ThreadPoolPriority,
        task: T,
    ) -> Result<(), (io::Error, T)> {
        let environ = callback_environ(priority, false);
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
}

#[inline]
fn callback_environ(priority: ThreadPoolPriority, runs_long: bool) -> TP_CALLBACK_ENVIRON_V3 {
    TP_CALLBACK_ENVIRON_V3 {
        Version: 3,
        Pool: 0,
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
        let pool = WindowsThreadPool::process_default();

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
    fn timer_fires_on_default_pool() {
        let pool = WindowsThreadPool::process_default();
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
        let pool = WindowsThreadPool::process_default();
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
