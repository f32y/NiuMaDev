use std::sync::{Arc, Weak};
use std::{ffi, io, mem, ptr};

use tracing::warn;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_MORE_DATA, GetLastError, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject,
};

/// Owns a Windows Job Object configured with `KILL_ON_JOB_CLOSE` so closing
/// the terminal terminates the shell and every descendant process.
pub(crate) struct KillOnCloseJob(Arc<JobHandle>);

struct JobHandle(HANDLE);

/// Non-owning observer for counting active processes in a session's job.
#[derive(Clone)]
pub struct ProcessTree(Weak<JobHandle>);

// Kernel handles can move across threads and are closed once by `JobHandle::drop`.
unsafe impl Send for JobHandle {}

unsafe impl Sync for JobHandle {}

impl KillOnCloseJob {
    pub(crate) fn new() -> io::Result<Self> {
        unsafe {
            let job = CreateJobObjectW(ptr::null(), ptr::null());

            if job.is_null() {
                return Err(io::Error::last_os_error());
            }

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = mem::zeroed();

            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast::<ffi::c_void>(),
                mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
            {
                let error = io::Error::last_os_error();

                CloseHandle(job);

                return Err(error);
            }

            Ok(Self(Arc::new(JobHandle(job))))
        }
    }

    pub(crate) unsafe fn assign_handle(&self, process: HANDLE) -> io::Result<()> {
        if unsafe { AssignProcessToJobObject(self.0.0, process) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub(crate) fn process_tree(&self) -> ProcessTree {
        ProcessTree(Arc::downgrade(&self.0))
    }
}

impl Drop for JobHandle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

impl ProcessTree {
    /// Count of processes in the job excluding the root shell itself.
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
