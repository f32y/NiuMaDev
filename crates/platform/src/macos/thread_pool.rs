//! macOS Grand Central Dispatch (GCD) thread pool backend.
//!
//! Dispatches work onto three process-lifetime labeled concurrent queues backed by the system QoS
//! global workqueues (`QOS_CLASS_USER_INITIATED`, `QOS_CLASS_DEFAULT`, and `QOS_CLASS_UTILITY`)
//! with per-work-item Objective-C autorelease pools (`DISPATCH_AUTORELEASE_FREQUENCY_WORK_ITEM`).
//!
//! Using labeled concurrent queues preserves full kernel `pthread_workqueue` dynamic scaling and
//! idle thread reclamation while making NiuMaDev work immediately distinguishable in Instruments,
//! `sample`, and crash reports.

use std::ffi::{CStr, c_char, c_int, c_ulong, c_void};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::sync::OnceLock;

use crate::thread_pool::{RawPoolTask, ThreadPoolPriority};

const QOS_CLASS_USER_INITIATED: u32 = 0x19;
const QOS_CLASS_DEFAULT: u32 = 0x15;
const QOS_CLASS_UTILITY: u32 = 0x11;

const DISPATCH_AUTORELEASE_FREQUENCY_WORK_ITEM: c_ulong = 1;

const HIGH_QUEUE_LABEL: &CStr = c"com.niumadev.pool.user-initiated";
const NORMAL_QUEUE_LABEL: &CStr = c"com.niumadev.pool.default";
const LOW_QUEUE_LABEL: &CStr = c"com.niumadev.pool.utility";

type DispatchQueue = *mut c_void;

type DispatchQueueAttr = *const c_void;

type DispatchFunction = unsafe extern "C" fn(*mut c_void);

unsafe extern "C" {
    static _dispatch_queue_attr_concurrent: c_void;

    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> DispatchQueue;

    fn dispatch_queue_attr_make_with_autorelease_frequency(
        attr: DispatchQueueAttr,
        frequency: c_ulong,
    ) -> DispatchQueueAttr;

    fn dispatch_queue_attr_make_with_qos_class(
        attr: DispatchQueueAttr,
        qos_class: u32,
        relative_priority: c_int,
    ) -> DispatchQueueAttr;

    fn dispatch_queue_create(label: *const c_char, attr: DispatchQueueAttr) -> DispatchQueue;

    fn dispatch_async_f(queue: DispatchQueue, context: *mut c_void, work: DispatchFunction);

    #[cfg(test)]
    fn dispatch_queue_get_label(queue: DispatchQueue) -> *const c_char;

    #[cfg(test)]
    fn dispatch_queue_get_qos_class(queue: DispatchQueue, relative_priority_ptr: *mut c_int)
    -> u32;
}

struct GcdQueues {
    high: DispatchQueue,
    normal: DispatchQueue,
    low: DispatchQueue,
}

// SAFETY: `dispatch_queue_t` handles are thread-safe and live for the entire process lifetime.
unsafe impl Send for GcdQueues {}

unsafe impl Sync for GcdQueues {}

static PROCESS_QUEUES: OnceLock<GcdQueues> = OnceLock::new();

fn create_labeled_concurrent_queue(label: &'static CStr, qos_class: u32) -> DispatchQueue {
    // SAFETY: `_dispatch_queue_attr_concurrent` is libdispatch's immortal concurrent queue attr,
    // `label` is a valid NUL-terminated static C string, and `qos_class` is a valid `<sys/qos.h>`
    // constant. Returned `dispatch_queue_attr_t` pointers are static singletons and do not need
    // `dispatch_release`.
    unsafe {
        let base_attr = ptr::addr_of!(_dispatch_queue_attr_concurrent);
        let ar_attr = dispatch_queue_attr_make_with_autorelease_frequency(
            base_attr,
            DISPATCH_AUTORELEASE_FREQUENCY_WORK_ITEM,
        );
        let qos_attr = dispatch_queue_attr_make_with_qos_class(ar_attr, qos_class, 0);
        let queue = dispatch_queue_create(label.as_ptr(), qos_attr);

        if !queue.is_null() {
            queue
        } else {
            dispatch_get_global_queue(qos_class as isize, 0)
        }
    }
}

fn process_queues() -> &'static GcdQueues {
    PROCESS_QUEUES.get_or_init(|| GcdQueues {
        high: create_labeled_concurrent_queue(HIGH_QUEUE_LABEL, QOS_CLASS_USER_INITIATED),
        normal: create_labeled_concurrent_queue(NORMAL_QUEUE_LABEL, QOS_CLASS_DEFAULT),
        low: create_labeled_concurrent_queue(LOW_QUEUE_LABEL, QOS_CLASS_UTILITY),
    })
}

#[inline]
fn queue_for_priority(priority: ThreadPoolPriority) -> DispatchQueue {
    let queues = process_queues();

    match priority {
        ThreadPoolPriority::High => queues.high,
        ThreadPoolPriority::Normal => queues.normal,
        ThreadPoolPriority::Low => queues.low,
    }
}

pub(crate) fn submit_raw<T: RawPoolTask>(
    priority: ThreadPoolPriority,
    _runs_long: bool,
    task: T,
) -> Result<(), (io::Error, T)> {
    let queue = queue_for_priority(priority);
    let ptr = task.into_raw_ptr();

    // SAFETY: `queue` is a valid process-lifetime concurrent GCD queue, `ptr` is uniquely owned
    // until `work_trampoline::<T>` reconstructs it once, and `work_trampoline` catches Rust panics
    // before returning across the C ABI boundary.
    unsafe {
        dispatch_async_f(queue, ptr.as_ptr(), work_trampoline::<T>);
    }

    Ok(())
}

unsafe extern "C" fn work_trampoline<T: RawPoolTask>(context: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `context` was produced by `T::into_raw_ptr` and is non-null.
        let task = unsafe { T::from_raw_ptr(NonNull::new_unchecked(context)) };
        task.run();
    }));
}

#[cfg(test)]
mod tests {
    use std::ffi::CStr;
    use std::ptr;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;
    use crate::thread_pool::OsThreadPool;

    fn current_queue_label() -> String {
        // Passing NULL (`DISPATCH_CURRENT_QUEUE_LABEL`) queries the active queue on this thread.
        let raw = unsafe { dispatch_queue_get_label(ptr::null_mut()) };

        if raw.is_null() {
            return String::new();
        }

        unsafe { CStr::from_ptr(raw) }
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn labeled_queues_have_expected_labels_and_qos_classes() {
        let cases = [
            (
                ThreadPoolPriority::High,
                HIGH_QUEUE_LABEL.to_str().unwrap(),
                QOS_CLASS_USER_INITIATED,
            ),
            (
                ThreadPoolPriority::Normal,
                NORMAL_QUEUE_LABEL.to_str().unwrap(),
                QOS_CLASS_DEFAULT,
            ),
            (
                ThreadPoolPriority::Low,
                LOW_QUEUE_LABEL.to_str().unwrap(),
                QOS_CLASS_UTILITY,
            ),
        ];

        let pool = OsThreadPool::process_default();

        for (priority, expected_label, expected_qos) in cases {
            let queue = queue_for_priority(priority);
            let actual_qos = unsafe { dispatch_queue_get_qos_class(queue, ptr::null_mut()) };
            assert_eq!(actual_qos, expected_qos);

            let (tx, rx) = mpsc::channel();
            pool.submit(priority, true, move || {
                let _ = tx.send(current_queue_label());
            })
            .expect("submit to GCD queue");

            let label = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("GCD task should run");
            assert_eq!(label, expected_label);
        }
    }
}
