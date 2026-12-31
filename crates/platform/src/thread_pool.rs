//! Cross-platform OS-managed process thread pool shared across Tokio, `gpui_tokio`, `WorkerPool`,
//! and platform background work.
//!
//! - On Windows, tasks dispatch onto the Windows process default thread pool (`TP_POOL == NULL`)
//!   with 3-tier callback priorities (`High` / `Normal` / `Low`) and `LongFunction` (`RunsLong`)
//!   hints.
//! - On macOS, tasks dispatch onto labeled concurrent Grand Central Dispatch (GCD) queues backed
//!   by the corresponding QoS global workqueues (`USER_INITIATED` / `DEFAULT` / `UTILITY`) with
//!   per-work-item Objective-C autorelease pools (`DISPATCH_AUTORELEASE_FREQUENCY_WORK_ITEM`).

use std::ffi::c_void;
use std::io;
use std::ptr::NonNull;
#[cfg(target_os = "windows")]
use std::time::Duration;

#[cfg(target_os = "macos")]
use crate::macos::thread_pool as imp;
#[cfg(target_os = "windows")]
use crate::windows::thread_pool as imp;

/// Scheduling priority mapped to Win32 `TP_CALLBACK_PRIORITY` on Windows and GCD QoS classes on
/// macOS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThreadPoolPriority {
    /// Latency-sensitive background work (`TP_CALLBACK_PRIORITY_HIGH` / `QOS_CLASS_USER_INITIATED`).
    High,
    /// Standard background work (`TP_CALLBACK_PRIORITY_NORMAL` / `QOS_CLASS_DEFAULT`).
    #[default]
    Normal,
    /// Throughput/I/O background work (`TP_CALLBACK_PRIORITY_LOW` / `QOS_CLASS_UTILITY`).
    Low,
}

/// Pointer-sized task that can be dispatched directly across an OS thread pool C/Win32 callback
/// boundary without an intermediate `Box` allocation.
pub trait RawPoolTask: Sized + Send + 'static {
    /// Consumes `self` into an opaque non-null pointer passed as `context` to the OS callback.
    fn into_raw_ptr(self) -> NonNull<c_void>;

    /// Reconstructs `Self` from a pointer previously returned by [`Self::into_raw_ptr`].
    ///
    /// # Safety
    /// `ptr` must originate from [`Self::into_raw_ptr`] and must only be reconstructed once.
    unsafe fn from_raw_ptr(ptr: NonNull<c_void>) -> Self;

    /// Executes the task on a thread pool worker thread.
    fn run(self);
}

pub(crate) struct ClosurePoolTask<F>(pub(crate) Box<F>);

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

/// Zero-sized handle targeting the OS-managed process default thread pool (Win32 default `TP_POOL`
/// on Windows, labeled QoS-backed GCD concurrent queues on macOS).
#[derive(Clone, Copy, Debug, Default)]
pub struct OsThreadPool;

impl OsThreadPool {
    /// Returns a handle targeting the OS-managed process default thread pool.
    pub const fn process_default() -> Self {
        Self
    }

    /// Submits a closure onto the OS thread pool with the given priority and `runs_long` hint.
    pub fn submit<F>(&self, priority: ThreadPoolPriority, runs_long: bool, f: F) -> io::Result<()>
    where
        F: FnOnce() + Send + 'static,
    {
        self.submit_raw(priority, runs_long, ClosurePoolTask(Box::new(f)))
            .map_err(|(err, _task)| err)
    }

    /// Submits a [`RawPoolTask`] directly onto the OS thread pool without extra boxing.
    ///
    /// On failure, ownership of `task` is returned alongside the OS error so the caller can
    /// decide whether to drop or handle it.
    pub fn submit_raw<T: RawPoolTask>(
        &self,
        priority: ThreadPoolPriority,
        runs_long: bool,
        task: T,
    ) -> Result<(), (io::Error, T)> {
        imp::submit_raw(priority, runs_long, task)
    }

    /// Schedules a [`RawPoolTask`] to run on the Windows process default thread pool after
    /// `duration`.
    #[cfg(target_os = "windows")]
    pub fn submit_raw_after<T: RawPoolTask>(
        &self,
        duration: Duration,
        priority: ThreadPoolPriority,
        task: T,
    ) -> Result<(), (io::Error, T)> {
        imp::submit_raw_after(duration, priority, task)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, mpsc};
    use std::time::Duration;

    use super::*;

    #[test]
    fn submits_concurrent_tasks_and_runs_long_without_starvation() {
        let pool = OsThreadPool::process_default();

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
    fn panic_inside_callback_is_caught_and_pool_keeps_working() {
        let pool = OsThreadPool::process_default();
        let (tx, rx) = mpsc::channel();

        pool.submit(ThreadPoolPriority::Normal, false, || {
            panic!("intentional test panic inside OS thread pool callback");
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
