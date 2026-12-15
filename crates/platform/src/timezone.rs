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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_local_timezone_returns_non_empty_name() {
        let tz = resolve_local_timezone();

        assert!(!tz.trim().is_empty());
    }
}
