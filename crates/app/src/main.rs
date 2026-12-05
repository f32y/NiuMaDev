#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

use std::time::Instant;

use mimalloc::MiMalloc;
use nmt_profiling::allocation::ProfilingAllocator;

#[global_allocator]
static GLOBAL_ALLOCATOR: ProfilingAllocator<MiMalloc> = ProfilingAllocator::new(MiMalloc);

fn main() {
    let started_at = Instant::now();

    nmt_app::run_application(started_at);
}
