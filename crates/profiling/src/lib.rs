//! Compile-time optional performance hooks and live memory probes.
//!
//! Without `--cfg enable_profiling`, allocation instrumentation compiles down
//! to direct calls with zero runtime sampling state.

pub use self::allocation::{enabled, set_enabled};

pub mod allocation;
pub mod memory;

/// Reports whether this binary was compiled with `--cfg enable_profiling`.
#[inline(always)]
pub const fn is_compiled_in() -> bool {
    cfg!(enable_profiling)
}
