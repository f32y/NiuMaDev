use std::sync::{Arc, Weak};
use std::{ffi, io, mem, ptr};

use tracing::warn;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_MORE_DATA, GetLastError, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject,
};

/// Owns a Windows Job Object configured with `KILL_ON_JOB_CLOSE` so closing the
/// handle (or unexpected host termination) terminates the root child and every
/// descendant process.
pub struct KillOnCloseJob(Arc<JobHandle>);

struct JobHandle(HANDLE);

/// Non-owning observer for counting active processes in a job object.
#[derive(Clone)]
pub struct ProcessTree(Weak<JobHandle>);

// Kernel handles can move across threads and are closed once by `JobHandle::drop`.
unsafe impl Send for JobHandle {}

unsafe impl Sync for JobHandle {}

impl KillOnCloseJob {
    /// Creates an anonymous non-inheritable Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
    pub fn new() -> io::Result<Self> {
        // SAFETY: Passing null attributes creates a non-inheritable anonymous Job Object.
        let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };

        if job.is_null() {
            return Err(io::Error::last_os_error());
        }

        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { mem::zeroed() };

        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        // SAFETY: `info` is properly initialized and lives for the duration of the call.
        let ok = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast::<ffi::c_void>(),
                mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };

        if ok == 0 {
            let error = io::Error::last_os_error();

            // SAFETY: `job` is a valid handle owned exclusively here.
            unsafe {
                CloseHandle(job);
            }

            return Err(error);
        }

        Ok(Self(Arc::new(JobHandle(job))))
    }

    /// Assigns `process` into this Job Object.
    ///
    /// # Safety
    ///
    /// `process` must be a valid Win32 process handle with sufficient access rights for
    /// `AssignProcessToJobObject`.
    pub unsafe fn assign_handle(&self, process: HANDLE) -> io::Result<()> {
        // SAFETY: Caller guarantees `process` is a valid Win32 process handle.
        if unsafe { AssignProcessToJobObject(self.0.0, process) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Reports whether `process` is currently assigned to this job.
    ///
    /// # Safety
    ///
    /// `process` must be a valid Win32 process handle with query access rights for
    /// `IsProcessInJob`.
    pub unsafe fn contains_process(&self, process: HANDLE) -> io::Result<bool> {
        let mut result = 0;

        // SAFETY: Caller guarantees `process` is a valid Win32 process handle.
        if unsafe { IsProcessInJob(process, self.0.0, &mut result) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(result != 0)
        }
    }

    pub fn process_tree(&self) -> ProcessTree {
        ProcessTree(Arc::downgrade(&self.0))
    }
}

impl Drop for JobHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is owned exclusively by `JobHandle` and closed once.
        unsafe { CloseHandle(self.0) };
    }
}

impl ProcessTree {
    /// Count of processes in the job excluding the root child itself.
    pub fn other_process_count(&self) -> usize {
        match self.process_count() {
            Ok(count) => count.saturating_sub(1),
            Err(error) => {
                warn!("failed to count child processes: {error}");

                0
            }
        }
    }

    pub fn process_count(&self) -> io::Result<usize> {
        self.0
            .upgrade()
            .map_or(Ok(0), |job| query_process_count(job.0))
    }
}

fn query_process_count(job: HANDLE) -> io::Result<usize> {
    #[repr(C)]
    struct PidListBuffer {
        list: JOBOBJECT_BASIC_PROCESS_ID_LIST,
        extra: [usize; 7],
    }

    let mut buffer: PidListBuffer = unsafe { mem::zeroed() };

    let result = unsafe {
        QueryInformationJobObject(
            job,
            JobObjectBasicProcessIdList,
            (&mut buffer as *mut PidListBuffer).cast::<ffi::c_void>(),
            mem::size_of::<PidListBuffer>() as u32,
            ptr::null_mut(),
        )
    };

    if result != 0 || unsafe { GetLastError() } == ERROR_MORE_DATA {
        Ok(buffer.list.NumberOfAssignedProcesses as usize)
    } else {
        Err(io::Error::last_os_error())
    }
}
