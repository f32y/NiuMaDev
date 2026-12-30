//! Dynamic bindings to low-level Windows `ntdll.dll` APIs for thread pool tuning
//! (`Tp*` / `Nt*WorkerFactory`) and IOCP handle waiting (`Nt*WaitCompletionPacket`).
//!
//! All entry points are resolved dynamically at runtime via `GetModuleHandleW` + `GetProcAddress`
//! so older Windows builds or compatibility layers degrade cleanly with
//! [`io::ErrorKind::Unsupported`] instead of failing at loader import time.

use std::ffi::{CStr, c_void};
use std::mem::{self, MaybeUninit};
use std::os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::sync::OnceLock;
use std::time::Duration;
use std::{io, ptr};

use windows_sys::Win32::Foundation::{
    HANDLE, HMODULE, NTSTATUS, RtlNtStatusToDosError, STATUS_CANCELLED, STATUS_PENDING,
    STATUS_SUCCESS, UNICODE_STRING,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::{
    PTP_CALLBACK_INSTANCE, PTP_POOL, TP_CALLBACK_ENVIRON_V3, TP_POOL_STACK_INFORMATION,
};
use windows_sys::w;

/// Access right permitting association and cancellation of a wait completion packet.
pub const WAIT_COMPLETION_PACKET_MODIFY_STATE: u32 = 0x0001;

/// Full standard access mask for a wait completion packet (`STANDARD_RIGHTS_REQUIRED | 0x1`).
pub const WAIT_COMPLETION_PACKET_ALL_ACCESS: u32 = 0x000F_0001;

/// Opaque handle to a thread pool job notification object returned by `TpAllocJobNotification`.
pub type TpJob = isize;

/// Callback invoked on a Windows thread pool worker when an associated Job Object posts an event.
///
/// The argument order matches `ntdll!TppJobCallback` on x86-64 Windows:
/// - `io_status_information`: `IO_STATUS_BLOCK::Information` (e.g. `JOB_OBJECT_MSG_*` or payload)
/// - `apc_context`: completion APC context (`LPOVERLAPPED` slot, e.g. process ID for job events)
/// - `io_status`: `IO_STATUS_BLOCK::Status`
pub type TpJobCallback = unsafe extern "system" fn(
    instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
    job: TpJob,
    io_status_information: usize,
    apc_context: *mut c_void,
    io_status: NTSTATUS,
);

/// Minimal `OBJECT_ATTRIBUTES` layout for native NT object creation syscalls.
#[repr(C)]
pub struct ObjectAttributes {
    pub length: u32,
    pub root_directory: HANDLE,
    pub object_name: *const UNICODE_STRING,
    pub attributes: u32,
    pub security_descriptor: *const c_void,
    pub security_quality_of_service: *const c_void,
}

/// Information classes accepted by `NtQueryInformationWorkerFactory` and
/// `NtSetInformationWorkerFactory` (`WORKERFACTORYINFOCLASS`).
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerFactoryInfoClass {
    Timeout = 0,
    RetryTimeout = 1,
    IdleTimeout = 2,
    BindingCount = 3,
    ThreadMinimum = 4,
    ThreadMaximum = 5,
    Paused = 6,
    BasicInformation = 7,
    AdjustThreadGoal = 8,
    CallbackType = 9,
    StackInformation = 10,
    ThreadBasePriority = 11,
    TimeoutWaiters = 12,
    Flags = 13,
    ThreadSoftMaximum = 14,
    ThreadCpuSets = 15,
}

/// Runtime metrics returned by `NtQueryInformationWorkerFactory` with
/// [`WorkerFactoryInfoClass::BasicInformation`] (`WORKER_FACTORY_BASIC_INFORMATION`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct WorkerFactoryBasicInformation {
    pub timeout: i64,
    pub retry_timeout: i64,
    pub idle_timeout: i64,
    pub paused: u8,
    pub timer_set: u8,
    pub queued_to_ex_worker: u8,
    pub may_create: u8,
    pub create_in_progress: u8,
    pub inserted_into_queue: u8,
    pub shutdown: u8,
    pub binding_count: u32,
    pub thread_minimum: u32,
    pub thread_maximum: u32,
    pub pending_worker_count: u32,
    pub waiting_worker_count: u32,
    pub total_worker_count: u32,
    pub release_count: u32,
    pub infinite_wait_goal: i64,
    pub start_routine: *mut c_void,
    pub start_parameter: *mut c_void,
    pub process_id: HANDLE,
    pub stack_reserve: usize,
    pub stack_commit: usize,
    pub last_thread_creation_status: NTSTATUS,
}

/// Raw function pointer typedefs matching `ntdll.dll` exports.
pub type TpSetDefaultPoolMaxThreadsFn = unsafe extern "system" fn(max_threads: u32);

pub type TpSetDefaultPoolStackInformationFn =
    unsafe extern "system" fn(stack_info: *const TP_POOL_STACK_INFORMATION) -> NTSTATUS;

pub type TpSetPoolMaxThreadsSoftLimitFn =
    unsafe extern "system" fn(pool: PTP_POOL, soft_limit: u32);

pub type TpSetPoolWorkerThreadIdleTimeoutFn =
    unsafe extern "system" fn(pool: PTP_POOL, timeout_100ns: i64) -> NTSTATUS;

pub type TpTrimPoolsFn = unsafe extern "system" fn();

pub type TpSetPoolThreadBasePriorityFn =
    unsafe extern "system" fn(pool: PTP_POOL, base_priority: i32) -> NTSTATUS;

pub type TpSetPoolThreadCpuSetsFn = unsafe extern "system" fn(
    pool: PTP_POOL,
    cpu_set_masks: *const u64,
    cpu_set_mask_count: u32,
) -> NTSTATUS;

pub type TpAllocJobNotificationFn = unsafe extern "system" fn(
    job_return: *mut TpJob,
    h_job: HANDLE,
    callback: TpJobCallback,
    context: *mut c_void,
    callback_environ: *const TP_CALLBACK_ENVIRON_V3,
) -> NTSTATUS;

pub type TpWaitForJobNotificationFn = unsafe extern "system" fn(job: TpJob);

pub type TpReleaseJobNotificationFn = unsafe extern "system" fn(job: TpJob);

pub type NtQueryInformationWorkerFactoryFn = unsafe extern "system" fn(
    worker_factory_handle: HANDLE,
    info_class: WorkerFactoryInfoClass,
    info: *mut c_void,
    info_length: u32,
    return_length: *mut u32,
) -> NTSTATUS;

pub type NtSetInformationWorkerFactoryFn = unsafe extern "system" fn(
    worker_factory_handle: HANDLE,
    info_class: WorkerFactoryInfoClass,
    info: *const c_void,
    info_length: u32,
) -> NTSTATUS;

pub type NtCreateWaitCompletionPacketFn = unsafe extern "system" fn(
    wait_completion_packet_handle: *mut HANDLE,
    desired_access: u32,
    object_attributes: *const ObjectAttributes,
) -> NTSTATUS;

pub type NtAssociateWaitCompletionPacketFn = unsafe extern "system" fn(
    wait_completion_packet_handle: HANDLE,
    io_completion_handle: HANDLE,
    target_object_handle: HANDLE,
    key_context: *mut c_void,
    apc_context: *mut c_void,
    io_status: NTSTATUS,
    io_status_information: usize,
    already_signaled: *mut u8,
) -> NTSTATUS;

pub type NtCancelWaitCompletionPacketFn = unsafe extern "system" fn(
    wait_completion_packet_handle: HANDLE,
    remove_signaled_packet: u8,
) -> NTSTATUS;

/// Result of cancelling a [`WaitCompletionPacket`] association.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitCancelOutcome {
    /// The pending wait (or queued completion packet when `remove_signaled_packet` was `true`)
    /// was cancelled before delivery.
    Cancelled,
    /// The target had already signaled and its packet was already queued or delivered.
    AlreadySignaled,
    /// The wait packet was not currently associated with any target handle.
    NotAssociated,
}

/// Returns `true` for non-negative `NTSTATUS` values (`NT_SUCCESS(status)`).
#[inline]
pub const fn nt_success(status: NTSTATUS) -> bool {
    status >= 0
}

/// Converts a failing `NTSTATUS` into a Win32-backed [`io::Error`].
pub fn ntstatus_to_io_error(status: NTSTATUS) -> io::Error {
    let win32_err = unsafe { RtlNtStatusToDosError(status) };
    io::Error::from_raw_os_error(win32_err as i32)
}

fn unsupported_symbol(name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("ntdll.dll export not available: {name}"),
    )
}

/// Dynamically resolved table of `ntdll.dll` thread pool and wait-packet entry points.
///
/// `ntdll.dll` remains mapped for the entire process lifetime, so storing resolved function
/// pointers in a single process-wide [`OnceLock`] avoids repeated `GetProcAddress` lookups and
/// holds no runtime or thread state.
pub struct NtApi {
    pub tp_set_default_pool_max_threads: Option<TpSetDefaultPoolMaxThreadsFn>,
    pub tp_set_default_pool_stack_information: Option<TpSetDefaultPoolStackInformationFn>,
    pub tp_set_pool_max_threads_soft_limit: Option<TpSetPoolMaxThreadsSoftLimitFn>,
    pub tp_set_pool_worker_thread_idle_timeout: Option<TpSetPoolWorkerThreadIdleTimeoutFn>,
    pub tp_trim_pools: Option<TpTrimPoolsFn>,
    pub tp_set_pool_thread_base_priority: Option<TpSetPoolThreadBasePriorityFn>,
    pub tp_set_pool_thread_cpu_sets: Option<TpSetPoolThreadCpuSetsFn>,
    pub tp_alloc_job_notification: Option<TpAllocJobNotificationFn>,
    pub tp_wait_for_job_notification: Option<TpWaitForJobNotificationFn>,
    pub tp_release_job_notification: Option<TpReleaseJobNotificationFn>,
    pub nt_query_information_worker_factory: Option<NtQueryInformationWorkerFactoryFn>,
    pub nt_set_information_worker_factory: Option<NtSetInformationWorkerFactoryFn>,
    pub nt_create_wait_completion_packet: Option<NtCreateWaitCompletionPacketFn>,
    pub nt_associate_wait_completion_packet: Option<NtAssociateWaitCompletionPacketFn>,
    pub nt_cancel_wait_completion_packet: Option<NtCancelWaitCompletionPacketFn>,
}

static NT_API: OnceLock<NtApi> = OnceLock::new();

impl NtApi {
    /// Returns the process-wide dynamically resolved `ntdll.dll` function table.
    pub fn get() -> &'static Self {
        NT_API.get_or_init(Self::load)
    }

    fn load() -> Self {
        let module = unsafe { GetModuleHandleW(w!("ntdll.dll")) };

        Self {
            tp_set_default_pool_max_threads: unsafe {
                resolve_proc(module, c"TpSetDefaultPoolMaxThreads")
            },
            tp_set_default_pool_stack_information: unsafe {
                resolve_proc(module, c"TpSetDefaultPoolStackInformation")
            },
            tp_set_pool_max_threads_soft_limit: unsafe {
                resolve_proc(module, c"TpSetPoolMaxThreadsSoftLimit")
            },
            tp_set_pool_worker_thread_idle_timeout: unsafe {
                resolve_proc(module, c"TpSetPoolWorkerThreadIdleTimeout")
            },
            tp_trim_pools: unsafe { resolve_proc(module, c"TpTrimPools") },
            tp_set_pool_thread_base_priority: unsafe {
                resolve_proc(module, c"TpSetPoolThreadBasePriority")
            },
            tp_set_pool_thread_cpu_sets: unsafe { resolve_proc(module, c"TpSetPoolThreadCpuSets") },
            tp_alloc_job_notification: unsafe { resolve_proc(module, c"TpAllocJobNotification") },
            tp_wait_for_job_notification: unsafe {
                resolve_proc(module, c"TpWaitForJobNotification")
            },
            tp_release_job_notification: unsafe {
                resolve_proc(module, c"TpReleaseJobNotification")
            },
            nt_query_information_worker_factory: unsafe {
                resolve_proc(module, c"NtQueryInformationWorkerFactory")
            },
            nt_set_information_worker_factory: unsafe {
                resolve_proc(module, c"NtSetInformationWorkerFactory")
            },
            nt_create_wait_completion_packet: unsafe {
                resolve_proc(module, c"NtCreateWaitCompletionPacket")
            },
            nt_associate_wait_completion_packet: unsafe {
                resolve_proc(module, c"NtAssociateWaitCompletionPacket")
            },
            nt_cancel_wait_completion_packet: unsafe {
                resolve_proc(module, c"NtCancelWaitCompletionPacket")
            },
        }
    }

    /// Raises the maximum worker thread count of the process default thread pool.
    ///
    /// Note: Windows enforces a monotonic high-water mark in `TpSetDefaultPoolMaxThreads`;
    /// values at or below the current default-pool maximum are ignored by `ntdll`.
    pub fn set_default_pool_max_threads(&self, max_threads: u32) -> io::Result<()> {
        let f = self
            .tp_set_default_pool_max_threads
            .ok_or_else(|| unsupported_symbol("TpSetDefaultPoolMaxThreads"))?;

        unsafe { f(max_threads) };

        Ok(())
    }

    /// Raises the stack reserve/commit sizes for worker threads in the process default pool.
    ///
    /// Note: `TpSetDefaultPoolStackInformation` is monotonic and only raises reserve/commit
    /// above existing settings.
    pub fn set_default_pool_stack_information(
        &self,
        stack_info: &TP_POOL_STACK_INFORMATION,
    ) -> io::Result<()> {
        let f = self
            .tp_set_default_pool_stack_information
            .ok_or_else(|| unsupported_symbol("TpSetDefaultPoolStackInformation"))?;
        let status = unsafe { f(stack_info) };

        if nt_success(status) {
            Ok(())
        } else {
            Err(ntstatus_to_io_error(status))
        }
    }

    /// Configures the stack reserve and commit sizes (in bytes) for newly created worker threads
    /// in the Windows process default thread pool.
    ///
    /// Call early at process startup before subsystems spawn default-pool workers; existing
    /// workers keep their original stack size, and subsequent calls are monotonic.
    pub fn set_default_pool_stack_size(
        &self,
        stack_reserve: usize,
        stack_commit: usize,
    ) -> io::Result<()> {
        let stack_info = TP_POOL_STACK_INFORMATION {
            StackReserve: stack_reserve,
            StackCommit: stack_commit,
        };

        self.set_default_pool_stack_information(&stack_info)
    }

    /// Sets the soft maximum worker thread count for a custom `TP_POOL`.
    ///
    /// `soft_limit` must fit within `0..=i32::MAX as u32`; negative signed values are rejected
    /// by `ntdll`.
    ///
    /// # Safety
    /// `pool` must be a valid non-null `PTP_POOL` handle returned by `CreateThreadpool`.
    pub unsafe fn set_pool_max_threads_soft_limit(
        &self,
        pool: PTP_POOL,
        soft_limit: u32,
    ) -> io::Result<()> {
        if pool == 0 || soft_limit > i32::MAX as u32 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid pool handle or soft limit",
            ));
        }

        let f = self
            .tp_set_pool_max_threads_soft_limit
            .ok_or_else(|| unsupported_symbol("TpSetPoolMaxThreadsSoftLimit"))?;

        unsafe { f(pool, soft_limit) };

        Ok(())
    }

    /// Sets the idle worker thread expiration timeout for a custom `TP_POOL`.
    ///
    /// `timeout` must be at least 100 nanoseconds; Windows requires a strictly negative
    /// relative 100ns interval and rejects zero or non-negative values.
    ///
    /// # Safety
    /// `pool` must be a valid non-null `PTP_POOL` handle returned by `CreateThreadpool`.
    pub unsafe fn set_pool_worker_thread_idle_timeout(
        &self,
        pool: PTP_POOL,
        timeout: Duration,
    ) -> io::Result<()> {
        if pool == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pool handle must be non-null",
            ));
        }

        let ticks = (timeout.as_nanos() / 100).min(i64::MAX as u128) as i64;

        if ticks <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "idle timeout must be at least 100ns",
            ));
        }

        let f = self
            .tp_set_pool_worker_thread_idle_timeout
            .ok_or_else(|| unsupported_symbol("TpSetPoolWorkerThreadIdleTimeout"))?;
        let status = unsafe { f(pool, -ticks) };

        if nt_success(status) {
            Ok(())
        } else {
            Err(ntstatus_to_io_error(status))
        }
    }

    /// Triggers trimming of idle worker threads and cached resources across process thread pools.
    pub fn trim_pools(&self) -> io::Result<()> {
        let f = self
            .tp_trim_pools
            .ok_or_else(|| unsupported_symbol("TpTrimPools"))?;

        unsafe { f() };

        Ok(())
    }

    /// Sets the OS base priority offset for worker threads in a custom `TP_POOL`.
    ///
    /// `ntdll` clamps values outside `-15..=15` to `-16` / `+16` (matching Win32
    /// `THREAD_PRIORITY_*` offsets such as `-2`, `-1`, `0`, `+1`, `+2`).
    ///
    /// # Safety
    /// `pool` must be a valid non-null `PTP_POOL` handle returned by `CreateThreadpool`.
    pub unsafe fn set_pool_thread_base_priority(
        &self,
        pool: PTP_POOL,
        base_priority: i32,
    ) -> io::Result<()> {
        let f = self
            .tp_set_pool_thread_base_priority
            .ok_or_else(|| unsupported_symbol("TpSetPoolThreadBasePriority"))?;
        let status = unsafe { f(pool, base_priority) };

        if nt_success(status) {
            Ok(())
        } else {
            Err(ntstatus_to_io_error(status))
        }
    }

    /// Configures CPU set bitmasks (one `u64` mask per processor group) for a custom `TP_POOL`.
    ///
    /// # Safety
    /// `pool` must be a valid non-null `PTP_POOL` handle returned by `CreateThreadpool`.
    pub unsafe fn set_pool_thread_cpu_sets(
        &self,
        pool: PTP_POOL,
        cpu_set_masks: &[u64],
    ) -> io::Result<()> {
        let count = u32::try_from(cpu_set_masks.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many CPU set masks"))?;
        let f = self
            .tp_set_pool_thread_cpu_sets
            .ok_or_else(|| unsupported_symbol("TpSetPoolThreadCpuSets"))?;
        let status = unsafe { f(pool, cpu_set_masks.as_ptr(), count) };

        if nt_success(status) {
            Ok(())
        } else {
            Err(ntstatus_to_io_error(status))
        }
    }

    /// Associates a Windows Job Object handle with a thread pool notification callback.
    ///
    /// # Safety
    /// `h_job` must be a valid Job Object handle. `context` and any resources accessed by
    /// `callback` must remain valid until [`Self::wait_for_job_notification`] and
    /// [`Self::release_job_notification`] complete.
    pub unsafe fn alloc_job_notification(
        &self,
        h_job: HANDLE,
        callback: TpJobCallback,
        context: *mut c_void,
        callback_environ: Option<&TP_CALLBACK_ENVIRON_V3>,
    ) -> io::Result<TpJob> {
        let f = self
            .tp_alloc_job_notification
            .ok_or_else(|| unsupported_symbol("TpAllocJobNotification"))?;
        let mut job: TpJob = 0;
        let environ_ptr = callback_environ.map_or(ptr::null(), ptr::from_ref);
        let status = unsafe { f(&mut job, h_job, callback, context, environ_ptr) };

        if nt_success(status) {
            Ok(job)
        } else {
            Err(ntstatus_to_io_error(status))
        }
    }

    /// Waits for any in-flight job notification callbacks for `job` to finish.
    ///
    /// # Safety
    /// `job` must be a valid `TpJob` allocated by [`Self::alloc_job_notification`] and not yet
    /// released.
    pub unsafe fn wait_for_job_notification(&self, job: TpJob) -> io::Result<()> {
        let f = self
            .tp_wait_for_job_notification
            .ok_or_else(|| unsupported_symbol("TpWaitForJobNotification"))?;

        unsafe { f(job) };

        Ok(())
    }

    /// Releases a `TpJob` allocated by [`Self::alloc_job_notification`].
    ///
    /// # Safety
    /// `job` must be a valid `TpJob` and must not be used again after release.
    pub unsafe fn release_job_notification(&self, job: TpJob) -> io::Result<()> {
        let f = self
            .tp_release_job_notification
            .ok_or_else(|| unsupported_symbol("TpReleaseJobNotification"))?;

        unsafe { f(job) };

        Ok(())
    }

    /// Queries arbitrary worker factory information (`NtQueryInformationWorkerFactory`).
    ///
    /// # Safety
    /// `worker_factory` must be valid, and `info` must point to a writable buffer of at least
    /// `info_length` bytes matching `info_class`.
    pub unsafe fn query_information_worker_factory(
        &self,
        worker_factory: HANDLE,
        info_class: WorkerFactoryInfoClass,
        info: *mut c_void,
        info_length: u32,
        return_length: Option<&mut u32>,
    ) -> io::Result<()> {
        let f = self
            .nt_query_information_worker_factory
            .ok_or_else(|| unsupported_symbol("NtQueryInformationWorkerFactory"))?;
        let return_len_ptr = return_length.map_or(ptr::null_mut(), ptr::from_mut);

        let status = unsafe {
            f(
                worker_factory,
                info_class,
                info,
                info_length,
                return_len_ptr,
            )
        };

        if nt_success(status) {
            Ok(())
        } else {
            Err(ntstatus_to_io_error(status))
        }
    }

    /// Sets worker factory information (`NtSetInformationWorkerFactory`).
    ///
    /// # Safety
    /// `worker_factory` must be valid, and `info` must point to a readable buffer of at least
    /// `info_length` bytes matching `info_class`.
    pub unsafe fn set_information_worker_factory(
        &self,
        worker_factory: HANDLE,
        info_class: WorkerFactoryInfoClass,
        info: *const c_void,
        info_length: u32,
    ) -> io::Result<()> {
        let f = self
            .nt_set_information_worker_factory
            .ok_or_else(|| unsupported_symbol("NtSetInformationWorkerFactory"))?;
        let status = unsafe { f(worker_factory, info_class, info, info_length) };

        if nt_success(status) {
            Ok(())
        } else {
            Err(ntstatus_to_io_error(status))
        }
    }

    /// Queries [`WorkerFactoryBasicInformation`] from a kernel worker factory handle.
    ///
    /// # Safety
    /// `worker_factory` must be a valid handle with `WORKER_FACTORY_QUERY_INFORMATION` access.
    pub unsafe fn query_worker_factory_basic_info(
        &self,
        worker_factory: HANDLE,
    ) -> io::Result<WorkerFactoryBasicInformation> {
        let mut info = MaybeUninit::<WorkerFactoryBasicInformation>::zeroed();
        let mut return_len: u32 = 0;

        unsafe {
            self.query_information_worker_factory(
                worker_factory,
                WorkerFactoryInfoClass::BasicInformation,
                info.as_mut_ptr().cast::<c_void>(),
                size_of::<WorkerFactoryBasicInformation>() as u32,
                Some(&mut return_len),
            )?;

            // SAFETY: The kernel populated `info` on `STATUS_SUCCESS`.
            Ok(info.assume_init())
        }
    }

    /// Creates a reusable kernel wait completion packet (`NtCreateWaitCompletionPacket`).
    pub fn create_wait_completion_packet(&self) -> io::Result<OwnedHandle> {
        let f = self
            .nt_create_wait_completion_packet
            .ok_or_else(|| unsupported_symbol("NtCreateWaitCompletionPacket"))?;
        let mut handle: HANDLE = ptr::null_mut();
        let status = unsafe { f(&mut handle, WAIT_COMPLETION_PACKET_ALL_ACCESS, ptr::null()) };

        if !nt_success(status) {
            return Err(ntstatus_to_io_error(status));
        }

        // SAFETY: `NtCreateWaitCompletionPacket` returned a fresh owned kernel handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle as RawHandle) })
    }

    /// Associates a wait completion packet with an IOCP and a waitable target handle
    /// (`NtAssociateWaitCompletionPacket`).
    ///
    /// Returns `Ok(true)` if `target_object` was already signaled at association time (in which
    /// case the kernel immediately queues the completion packet onto `io_completion`), or
    /// `Ok(false)` if the kernel will queue the completion packet asynchronously once
    /// `target_object` signals.
    ///
    /// # Safety
    /// All handles must be valid. `key_context` and `apc_context` are delivered back verbatim
    /// via `GetQueuedCompletionStatus` / `NtRemoveIoCompletion` and must uphold whatever
    /// ownership invariants the IOCP consumer expects.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn associate_wait_completion_packet(
        &self,
        wait_packet: BorrowedHandle<'_>,
        io_completion: BorrowedHandle<'_>,
        target_object: BorrowedHandle<'_>,
        key_context: *mut c_void,
        apc_context: *mut c_void,
        io_status: NTSTATUS,
        io_status_information: usize,
    ) -> io::Result<bool> {
        let f = self
            .nt_associate_wait_completion_packet
            .ok_or_else(|| unsupported_symbol("NtAssociateWaitCompletionPacket"))?;
        let mut already_signaled: u8 = 0;

        let status = unsafe {
            f(
                wait_packet.as_raw_handle() as HANDLE,
                io_completion.as_raw_handle() as HANDLE,
                target_object.as_raw_handle() as HANDLE,
                key_context,
                apc_context,
                io_status,
                io_status_information,
                &mut already_signaled,
            )
        };

        if nt_success(status) {
            Ok(already_signaled != 0)
        } else {
            Err(ntstatus_to_io_error(status))
        }
    }

    /// Cancels an active wait completion packet association (`NtCancelWaitCompletionPacket`).
    pub fn cancel_wait_completion_packet(
        &self,
        wait_packet: BorrowedHandle<'_>,
        remove_signaled_packet: bool,
    ) -> io::Result<WaitCancelOutcome> {
        let f = self
            .nt_cancel_wait_completion_packet
            .ok_or_else(|| unsupported_symbol("NtCancelWaitCompletionPacket"))?;

        let status = unsafe {
            f(
                wait_packet.as_raw_handle() as HANDLE,
                u8::from(remove_signaled_packet),
            )
        };

        match status {
            STATUS_SUCCESS => Ok(WaitCancelOutcome::Cancelled),
            STATUS_PENDING => Ok(WaitCancelOutcome::AlreadySignaled),
            STATUS_CANCELLED => Ok(WaitCancelOutcome::NotAssociated),
            _ if nt_success(status) => Ok(WaitCancelOutcome::Cancelled),
            _ => Err(ntstatus_to_io_error(status)),
        }
    }
}

/// Owned RAII wrapper around a Windows kernel wait completion packet handle.
///
/// Allows binding any waitable kernel object (process handle, event, semaphore, job) directly
/// to an existing IOCP with zero dedicated wait threads.
pub struct WaitCompletionPacket {
    handle: OwnedHandle,
}

impl WaitCompletionPacket {
    /// Allocates a new kernel wait completion packet.
    pub fn new() -> io::Result<Self> {
        let handle = NtApi::get().create_wait_completion_packet()?;
        Ok(Self { handle })
    }

    /// Returns the underlying raw kernel `HANDLE`.
    pub fn as_raw_handle(&self) -> HANDLE {
        self.handle.as_raw_handle() as HANDLE
    }

    /// Associates this packet with `io_completion` and `target_object` for a one-shot
    /// notification. Returns `Ok(true)` if `target_object` was already signaled.
    ///
    /// # Safety
    /// Same requirements as [`NtApi::associate_wait_completion_packet`].
    pub unsafe fn associate(
        &self,
        io_completion: BorrowedHandle<'_>,
        target_object: BorrowedHandle<'_>,
        key_context: usize,
        apc_context: usize,
        io_status: NTSTATUS,
        io_status_information: usize,
    ) -> io::Result<bool> {
        unsafe {
            NtApi::get().associate_wait_completion_packet(
                BorrowedHandle::borrow_raw(self.handle.as_raw_handle()),
                io_completion,
                target_object,
                key_context as *mut c_void,
                apc_context as *mut c_void,
                io_status,
                io_status_information,
            )
        }
    }

    /// Cancels an active association, optionally removing a queued-but-unconsumed packet from
    /// the IOCP.
    pub fn cancel(&self, remove_signaled_packet: bool) -> io::Result<WaitCancelOutcome> {
        let borrowed = unsafe { BorrowedHandle::borrow_raw(self.handle.as_raw_handle()) };
        NtApi::get().cancel_wait_completion_packet(borrowed, remove_signaled_packet)
    }
}

/// Resolves a typed function pointer from `module`.
///
/// # Safety
/// `F` must be a `extern "system" fn(...)` pointer whose ABI matches the exported symbol `name`.
unsafe fn resolve_proc<F: Copy>(module: HMODULE, name: &CStr) -> Option<F> {
    if module.is_null() {
        return None;
    }

    let proc = unsafe { GetProcAddress(module, name.as_ptr().cast::<u8>()) }?;

    // SAFETY: Caller guarantees `F` matches the target export ABI and has function-pointer size.
    debug_assert_eq!(size_of::<F>(), size_of::<usize>());
    Some(unsafe { mem::transmute_copy(&proc) })
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::IO::{CreateIoCompletionPort, GetQueuedCompletionStatus};
    use windows_sys::Win32::System::JobObjects::CreateJobObjectW;
    use windows_sys::Win32::System::Threading::{
        CloseThreadpool, CreateEventW, CreateThreadpool, SetEvent, THREAD_PRIORITY_BELOW_NORMAL,
    };

    use super::*;

    #[test]
    fn resolves_all_expected_ntdll_exports() {
        let api = NtApi::get();

        assert!(api.tp_set_default_pool_max_threads.is_some());
        assert!(api.tp_set_default_pool_stack_information.is_some());
        assert!(api.tp_set_pool_max_threads_soft_limit.is_some());
        assert!(api.tp_set_pool_worker_thread_idle_timeout.is_some());
        assert!(api.tp_trim_pools.is_some());
        assert!(api.tp_set_pool_thread_base_priority.is_some());
        assert!(api.tp_set_pool_thread_cpu_sets.is_some());
        assert!(api.tp_alloc_job_notification.is_some());
        assert!(api.tp_wait_for_job_notification.is_some());
        assert!(api.tp_release_job_notification.is_some());
        assert!(api.nt_query_information_worker_factory.is_some());
        assert!(api.nt_set_information_worker_factory.is_some());
        assert!(api.nt_create_wait_completion_packet.is_some());
        assert!(api.nt_associate_wait_completion_packet.is_some());
        assert!(api.nt_cancel_wait_completion_packet.is_some());

        #[cfg(target_pointer_width = "64")]
        assert_eq!(size_of::<WorkerFactoryBasicInformation>(), 0x78);
    }

    #[test]
    fn custom_pool_tuning_and_trim_apis_succeed() {
        let api = NtApi::get();

        let raw_pool = unsafe { CreateThreadpool(ptr::null()) };
        assert_ne!(raw_pool, 0, "CreateThreadpool failed");

        unsafe {
            api.set_pool_max_threads_soft_limit(raw_pool, 8)
                .expect("TpSetPoolMaxThreadsSoftLimit");
            api.set_pool_worker_thread_idle_timeout(raw_pool, Duration::from_secs(5))
                .expect("TpSetPoolWorkerThreadIdleTimeout");
            api.set_pool_thread_base_priority(raw_pool, THREAD_PRIORITY_BELOW_NORMAL)
                .expect("TpSetPoolThreadBasePriority");
            api.set_pool_thread_cpu_sets(raw_pool, &[1u64])
                .expect("TpSetPoolThreadCpuSets");
            CloseThreadpool(raw_pool);
        }

        // Calling `TpSetDefaultPoolMaxThreads` with a small value is a safe monotonic no-op,
        // and `TpSetDefaultPoolStackInformation` sets a 2 MiB reserve / 64 KiB commit floor.
        api.set_default_pool_max_threads(1)
            .expect("TpSetDefaultPoolMaxThreads");
        api.set_default_pool_stack_size(2 * 1024 * 1024, 64 * 1024)
            .expect("TpSetDefaultPoolStackInformation");
        api.trim_pools().expect("TpTrimPools");
    }

    #[test]
    fn wait_completion_packet_delivers_and_cancels_on_iocp() {
        let iocp_raw =
            unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, ptr::null_mut(), 0, 1) };

        assert!(!iocp_raw.is_null(), "CreateIoCompletionPort failed");
        let iocp = unsafe { OwnedHandle::from_raw_handle(iocp_raw as RawHandle) };

        let event_raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        assert!(!event_raw.is_null(), "CreateEventW failed");
        let event = unsafe { OwnedHandle::from_raw_handle(event_raw as RawHandle) };

        let packet = WaitCompletionPacket::new().expect("NtCreateWaitCompletionPacket");

        // Associate before signaling: should report `already_signaled == false`.
        let already_signaled = unsafe {
            packet
                .associate(
                    BorrowedHandle::borrow_raw(iocp.as_raw_handle()),
                    BorrowedHandle::borrow_raw(event.as_raw_handle()),
                    0x1234,
                    0x5678,
                    STATUS_SUCCESS,
                    99,
                )
                .expect("associate wait packet")
        };

        assert!(!already_signaled);

        // Cancel before signaling: should cancel cleanly.
        let outcome = packet.cancel(true).expect("cancel pending wait");
        assert_eq!(outcome, WaitCancelOutcome::Cancelled);

        // Re-associate, then signal the event and dequeue from the IOCP with zero wait threads.
        let already_signaled = unsafe {
            packet
                .associate(
                    BorrowedHandle::borrow_raw(iocp.as_raw_handle()),
                    BorrowedHandle::borrow_raw(event.as_raw_handle()),
                    0xABCD,
                    0xEF01,
                    STATUS_SUCCESS,
                    42,
                )
                .expect("re-associate wait packet")
        };

        assert!(!already_signaled);
        assert_ne!(unsafe { SetEvent(event.as_raw_handle() as HANDLE) }, 0);

        let mut bytes: u32 = 0;
        let mut key: usize = 0;
        let mut overlapped = ptr::null_mut();

        let ok = unsafe {
            GetQueuedCompletionStatus(
                iocp.as_raw_handle() as HANDLE,
                &mut bytes,
                &mut key,
                &mut overlapped,
                2000,
            )
        };

        assert_ne!(ok, 0, "IOCP should receive wait completion packet");
        assert_eq!(bytes, 42);
        assert_eq!(key, 0xABCD);
        assert_eq!(overlapped as usize, 0xEF01);

        // Cancelling an already-dequeued (unassociated) packet reports `NotAssociated`
        // (`STATUS_CANCELLED`).
        let unassociated = packet.cancel(false).expect("cancel unassociated packet");
        assert_eq!(unassociated, WaitCancelOutcome::NotAssociated);

        // Associating an already-signaled manual-reset event reports `already_signaled == true`
        // and immediately queues the completion packet onto the IOCP.
        let already_signaled = unsafe {
            packet
                .associate(
                    BorrowedHandle::borrow_raw(iocp.as_raw_handle()),
                    BorrowedHandle::borrow_raw(event.as_raw_handle()),
                    0x2222,
                    0x3333,
                    STATUS_SUCCESS,
                    7,
                )
                .expect("associate already-signaled event")
        };

        assert!(already_signaled);

        let queued = unsafe {
            GetQueuedCompletionStatus(
                iocp.as_raw_handle() as HANDLE,
                &mut bytes,
                &mut key,
                &mut overlapped,
                0,
            )
        };

        assert_ne!(
            queued, 0,
            "already-signaled association should immediately queue onto IOCP"
        );
        assert_eq!(bytes, 7);
        assert_eq!(key, 0x2222);
        assert_eq!(overlapped as usize, 0x3333);

        // Associate an unsignaled event, signal it, then verify `remove_signaled_packet = false`
        // reports `AlreadySignaled` (`STATUS_PENDING`) and `remove_signaled_packet = true`
        // removes the queued packet (`STATUS_SUCCESS` -> `Cancelled`).
        let event2_raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        assert!(!event2_raw.is_null(), "CreateEventW failed");
        let event2 = unsafe { OwnedHandle::from_raw_handle(event2_raw as RawHandle) };

        let already_signaled = unsafe {
            packet
                .associate(
                    BorrowedHandle::borrow_raw(iocp.as_raw_handle()),
                    BorrowedHandle::borrow_raw(event2.as_raw_handle()),
                    0x4444,
                    0x5555,
                    STATUS_SUCCESS,
                    9,
                )
                .expect("associate second event")
        };

        assert!(!already_signaled);
        assert_ne!(unsafe { SetEvent(event2.as_raw_handle() as HANDLE) }, 0);

        let pending = packet
            .cancel(false)
            .expect("cancel queued packet without removal");
        assert_eq!(pending, WaitCancelOutcome::AlreadySignaled);

        let removed = packet
            .cancel(true)
            .expect("cancel and remove queued packet");
        assert_eq!(removed, WaitCancelOutcome::Cancelled);
    }

    #[test]
    fn job_notification_alloc_wait_and_release_lifecycle() {
        unsafe extern "system" fn on_job_event(
            _instance: PTP_CALLBACK_INSTANCE,
            context: *mut c_void,
            _job: TpJob,
            io_status_information: usize,
            _apc_context: *mut c_void,
            _io_status: NTSTATUS,
        ) {
            if !context.is_null() {
                let tx = unsafe { &*(context as *const mpsc::Sender<usize>) };
                let _ = tx.send(io_status_information);
            }
        }

        let job_raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        assert!(!job_raw.is_null(), "CreateJobObjectW failed");
        let job_handle = unsafe { OwnedHandle::from_raw_handle(job_raw as RawHandle) };

        let (tx, _rx) = mpsc::channel::<usize>();
        let api = NtApi::get();

        let tp_job = unsafe {
            api.alloc_job_notification(
                job_handle.as_raw_handle() as HANDLE,
                on_job_event,
                ptr::from_ref(&tx).cast_mut().cast::<c_void>(),
                None,
            )
            .expect("TpAllocJobNotification")
        };

        assert_ne!(tp_job, 0);

        unsafe {
            api.wait_for_job_notification(tp_job)
                .expect("TpWaitForJobNotification");
            api.release_job_notification(tp_job)
                .expect("TpReleaseJobNotification");
        }
    }
}
