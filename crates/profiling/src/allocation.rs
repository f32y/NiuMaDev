#[cfg(not(enable_profiling))]
pub use self::disabled::*;
#[cfg(enable_profiling)]
pub use self::enabled::*;

#[cfg(not(enable_profiling))]
mod disabled;
#[cfg(enable_profiling)]
mod enabled;
