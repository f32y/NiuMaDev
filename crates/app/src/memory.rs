//! Readable memory formatting helpers.

const BYTES_PER_MIB: f64 = 1024.0 * 1024.0;

/// Formats a byte count as mebibytes with one decimal digit.
pub fn format_mib(bytes: u64) -> String {
    let mib = bytes as f64 / BYTES_PER_MIB;
    format!("{mib:.1} MiB")
}
