//! Windows Job Objects, process tree counting, and headless process creation flags.

use std::os::windows::process::CommandExt as _;
use std::process::Command;
use std::sync::{Arc, Weak};
use std::{ffi, io, mem, ptr};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_MORE_DATA, GetLastError, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

pub(crate) fn configure_no_window(command: &mut Command) {
    command.creation_flags(CREATE_NO_WINDOW);
}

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
    pub fn process_count(&self) -> io::Result<usize> {
        self.0
            .upgrade()
            .map_or(Ok(0), |job| query_process_count(job.0))
    }

    /// Returns all active OS process IDs currently assigned to this Job Object.
    pub fn pids(&self) -> io::Result<Vec<u32>> {
        self.0
            .upgrade()
            .map_or(Ok(Vec::new()), |job| query_process_ids(job.0))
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

fn query_process_ids(job: HANDLE) -> io::Result<Vec<u32>> {
    let header_words = mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList)
        .div_ceil(mem::size_of::<usize>());

    let mut capacity = 32usize;

    loop {
        let mut storage = vec![0usize; header_words + capacity];

        let byte_len = u32::try_from(storage.len() * mem::size_of::<usize>())
            .map_err(|_| io::Error::other("job process list buffer exceeds u32"))?;

        // SAFETY: `storage` is usize-aligned and sized for `header_words + capacity` entries.
        let result = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicProcessIdList,
                storage.as_mut_ptr().cast::<ffi::c_void>(),
                byte_len,
                ptr::null_mut(),
            )
        };

        let header = unsafe { &*(storage.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>()) };

        if result != 0 {
            let count = (header.NumberOfProcessIdsInList as usize).min(capacity);
            let list_ptr = ptr::addr_of!(header.ProcessIdList) as *const usize;

            let mut pids = Vec::with_capacity(count);

            for idx in 0..count {
                // SAFETY: `count <= capacity` fits inside `storage` past the header.
                let raw_pid = unsafe { *list_ptr.add(idx) };

                if let Ok(pid) = u32::try_from(raw_pid)
                    && pid != 0
                {
                    pids.push(pid);
                }
            }

            return Ok(pids);
        }

        if unsafe { GetLastError() } == ERROR_MORE_DATA {
            let needed = (header.NumberOfAssignedProcesses as usize).saturating_add(8);

            capacity = needed.max(capacity * 2);

            continue;
        }

        return Err(io::Error::last_os_error());
    }
}
