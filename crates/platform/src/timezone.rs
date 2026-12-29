//! Host operating system IANA timezone resolution.

/// Resolves the host OS IANA timezone identifier (e.g. `Asia/Shanghai`, `America/New_York`),
/// falling back to `"UTC"` if platform detection fails or yields an empty value.
pub fn resolve_local_timezone() -> String {
    match iana_time_zone::get_timezone() {
        Ok(tz) => {
            let trimmed = tz.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
            "UTC".to_string()
        }
        Err(_) => "UTC".to_string(),
    }
}
