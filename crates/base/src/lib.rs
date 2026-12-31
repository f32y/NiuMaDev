//! Shared zero-IO foundational primitives, typed identifiers, errors, formatting, path
//! normalization, timestamps, and serde/text helpers used across all workspace crates.

pub use self::heap_size::HeapSize;
pub use self::shell::{format_shell_args, parse_shell_args, parse_shell_args_for_platform};
pub use self::time::now_ms;
pub use self::url::is_loopback_host;
pub use self::utils::FieldUpdate;

pub mod error;
pub mod format;
pub mod heap_size;
pub mod id;
pub mod macros;
pub mod path;
pub mod shell;
pub mod text;
pub mod time;
pub mod url;
pub mod utils;
