//! Compile-time optional performance hooks and allocation instrumentation.
//!
//! Without `--cfg enable_profiling`, allocation instrumentation compiles down
//! to direct calls with zero runtime sampling state.

pub use self::allocation::{enabled, set_enabled};

pub mod allocation;
