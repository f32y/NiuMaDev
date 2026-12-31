//! Windows process default thread pool (Vista / Win7+ V3 `TP_POOL`) backend.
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

use crate::thread_pool::{RawPoolTask, ThreadPoolPriority};

/// `TP_CALLBACK_ENVIRON_V3::u::s::LongFunction` bit (bit 0 in `winnt.h`).
const TP_CALLBACK_LONG_FUNCTION_FLAG: u32 = 1;

const fn to_win32_priority(priority: ThreadPoolPriority) -> TP_CALLBACK_PRIORITY {
    match priority {
        ThreadPoolPriority::High => TP_CALLBACK_PRIORITY_HIGH,
        ThreadPoolPriority::Normal => TP_CALLBACK_PRIORITY_NORMAL,
        ThreadPoolPriority::Low => TP_CALLBACK_PRIORITY_LOW,
    }
}

pub(crate) fn submit_raw<T: RawPoolTask>(
    priority: ThreadPoolPriority,
    runs_long: bool,
    task: T,
) -> Result<(), (io::Error, T)> {
    let environ = callback_environ(priority, runs_long);
    let ptr = task.into_raw_ptr();

    let ok =
        unsafe { TrySubmitThreadpoolCallback(Some(work_trampoline::<T>), ptr.as_ptr(), &environ) };

    if ok == 0 {
        let err = io::Error::last_os_error();
        // SAFETY: Submission failed, so the kernel will never invoke `work_trampoline`.
        let task = unsafe { T::from_raw_ptr(ptr) };
        return Err((err, task));
    }

    Ok(())
}

pub(crate) fn submit_raw_after<T: RawPoolTask>(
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
        CallbackPriority: to_win32_priority(priority),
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
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use crate::thread_pool::{ClosurePoolTask, OsThreadPool, ThreadPoolPriority};

    #[test]
    fn timer_fires_on_default_pool() {
        let pool = OsThreadPool::process_default();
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
}
