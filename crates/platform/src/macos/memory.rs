//! macOS resident memory (RSS) query via `mach2::task::task_info`.

use std::mem::MaybeUninit;

use mach2::kern_return::KERN_SUCCESS;
use mach2::task::task_info;
use mach2::task_info::{
    MACH_TASK_BASIC_INFO, MACH_TASK_BASIC_INFO_COUNT, mach_task_basic_info, task_info_t,
};
use mach2::traps::mach_task_self;

pub(crate) fn read_resident_bytes() -> Option<u64> {
    let mut info = MaybeUninit::<mach_task_basic_info>::uninit();
    let mut count = MACH_TASK_BASIC_INFO_COUNT;

    let status = unsafe {
        task_info(
            mach_task_self(),
            MACH_TASK_BASIC_INFO,
            info.as_mut_ptr() as task_info_t,
            &mut count,
        )
    };

    if status != KERN_SUCCESS {
        return None;
    }

    let info = unsafe { info.assume_init() };

    Some(info.resident_size)
}
