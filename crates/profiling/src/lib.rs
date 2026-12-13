//! Compile-time optional performance hooks and live memory probes.
//!
//! Without `--cfg enable_profiling`, allocation instrumentation compiles down
//! to direct calls with zero runtime sampling state.

pub use self::allocation::{enabled, set_enabled};

pub mod allocation;
pub mod memory;
