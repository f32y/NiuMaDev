//! Compile-time optional performance hooks and live memory probes.
//!
//! Without `--cfg enable_profiling`, allocation instrumentation compiles down
//! to direct calls with zero runtime sampling state.

pub mod allocation;
pub mod memory;

/// Toggles runtime allocation counting when compiled with `--cfg enable_profiling`.
#[inline]
pub fn set_enabled(enabled: bool) {
    allocation::set_enabled(enabled);
}

/// Reports whether runtime allocation counting is currently active.
#[inline(always)]
pub fn enabled() -> bool {
    allocation::enabled()
}

/// Reports whether this binary was compiled with `--cfg enable_profiling`.
#[inline(always)]
pub const fn is_compiled_in() -> bool {
    cfg!(enable_profiling)
}
