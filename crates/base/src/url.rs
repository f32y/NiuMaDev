//! Pure external URL validation and RFC 3986 URI scheme detection shared across workspace crates.

use std::net::{Ipv4Addr, Ipv6Addr};

use crate::path::{is_windows_drive_path, strip_ascii_prefix};

/// Returns whether `host` points to a loopback address (`localhost`, `127.0.0.0/8`, or `::1`,
/// accepting optional `[...]` brackets around IPv6 literals).
pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();

    if trimmed.is_empty() {
        return false;
    }
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }

    if let Some(bracketed) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return bracketed
            .parse::<Ipv6Addr>()
            .is_ok_and(|addr| addr.is_loopback());
    }
    if let Ok(addr) = trimmed.parse::<Ipv4Addr>() {
        return addr.is_loopback();
    }
    if let Ok(addr) = trimmed.parse::<Ipv6Addr>() {
        return addr.is_loopback();
    }

    false
}

/// Validates an external HTTP/HTTPS URL and returns a trimmed copy with a lowercase scheme.
///
/// Rejects empty strings, control characters, embedded whitespace, non-HTTP(S) schemes, and
/// URLs without a non-empty host authority.
pub fn sanitize_external_http_url(raw: &str) -> Option<String> {
    let (scheme, rest) = split_safe_http_url(raw)?;
    Some(format!("{scheme}://{rest}"))
}

/// Returns `true` when `raw` is a valid trimmed `http://` or `https://` URL with a non-empty host
/// and no control characters or embedded whitespace.
pub fn is_safe_http_url(raw: &str) -> bool {
    split_safe_http_url(raw).is_some()
}

/// Returns `true` when `raw` uses an allowed external scheme (`http://`, `https://`, `mailto:`,
/// or `tel:`, matched ASCII case-insensitively) with a valid non-empty target.
pub fn is_allowed_external_url(raw: &str) -> bool {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return false;
    }
    if is_safe_http_url(trimmed) {
        return true;
    }
    if trimmed.chars().any(char::is_control) {
        return false;
    }

    if let Some(rest) =
        strip_ascii_prefix(trimmed, "mailto:").or_else(|| strip_ascii_prefix(trimmed, "tel:"))
    {
        return !rest.trim().is_empty();
    }

    false
}

/// Returns `true` when `raw` begins with an RFC 3986 URI scheme (`ALPHA *(ALPHA / DIGIT / "+" / "-" / ".") ":"`)
/// other than a Windows drive letter prefix such as `C:`, `C:/...`, or `C:\...`.
pub fn has_non_drive_uri_scheme(raw: &str) -> bool {
    let trimmed = raw.trim();

    let Some(colon) = trimmed.find(':') else {
        return false;
    };
    if colon == 1 && is_windows_drive_path(trimmed) {
        return false;
    }

    let prefix = &trimmed[..colon];

    !prefix.is_empty()
        && prefix.as_bytes()[0].is_ascii_alphabetic()
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
}

fn split_safe_http_url(raw: &str) -> Option<(&'static str, &str)> {
    let trimmed = raw.trim();

    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return None;
    }

    let (scheme, rest) = strip_ascii_prefix(trimmed, "https://")
        .map(|after| ("https", after))
        .or_else(|| strip_ascii_prefix(trimmed, "http://").map(|after| ("http", after)))?;

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");

    if !has_non_empty_host(authority) {
        return None;
    }

    Some((scheme, rest))
}

fn has_non_empty_host(authority: &str) -> bool {
    if authority.is_empty() {
        return false;
    }

    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, rest)| rest);

    if host_port.is_empty() {
        return false;
    }

    if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((ipv6_host, after_close)) = after_open.split_once(']') else {
            return false;
        };
        if ipv6_host.is_empty() {
            return false;
        }

        return after_close.is_empty()
            || after_close
                .strip_prefix(':')
                .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
    }

    match host_port.split_once(':') {
        Some((host, port)) => {
            !host.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
        }
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_sanitizes_http_and_https_urls() {
        assert_eq!(
            sanitize_external_http_url("  HTTPS://nmd.f32.io/auth?code=1  "),
            Some("https://nmd.f32.io/auth?code=1".to_string())
        );
        assert_eq!(
            sanitize_external_http_url("http://127.0.0.1:8080/callback"),
            Some("http://127.0.0.1:8080/callback".to_string())
        );
        assert_eq!(
            sanitize_external_http_url("http://[::1]:8080/health"),
            Some("http://[::1]:8080/health".to_string())
        );
        assert!(is_safe_http_url("https://example.com"));

        for blocked in [
            "",
            "   ",
            "http://",
            "https:///",
            "https://?query=1",
            "https://:8080/path",
            "https://user@/path",
            "https://[::1/bad",
            "https://example.com/a b",
            "https://example.com/\nfoo",
            "javascript:alert(1)",
            "JAVASCRIPT:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "file:///etc/passwd",
            "mailto:dev@example.com",
            "tel:+15551234567",
            "not a url",
        ] {
            assert!(!is_safe_http_url(blocked), "should reject {blocked:?}");
            assert_eq!(sanitize_external_http_url(blocked), None);
        }
    }

    #[test]
    fn allows_http_mailto_and_tel_as_external_urls() {
        assert!(is_allowed_external_url("https://example.com/docs"));
        assert!(is_allowed_external_url("HTTP://localhost:3000"));
        assert!(is_allowed_external_url("mailto:dev@example.com"));
        assert!(is_allowed_external_url("MAILTO:dev@example.com"));
        assert!(is_allowed_external_url("tel:+15551234567"));

        for blocked in [
            "mailto:",
            "mailto:   ",
            "tel:",
            "javascript:alert(1)",
            "data:text/plain,hi",
            "file:///tmp/a.txt",
            "http://",
            "mailto:dev@example.com\ncc:evil",
        ] {
            assert!(
                !is_allowed_external_url(blocked),
                "should reject external url {blocked:?}"
            );
        }
    }

    #[test]
    fn detects_non_drive_uri_schemes_without_confusing_windows_drives() {
        assert!(has_non_drive_uri_scheme("javascript:alert(1)"));
        assert!(has_non_drive_uri_scheme("data:image/png;base64,abc"));
        assert!(has_non_drive_uri_scheme("file://remote.example/share/a"));
        assert!(has_non_drive_uri_scheme("shortcuts://run-shortcut"));
        assert!(has_non_drive_uri_scheme("ms-excel:ofe|u|https://a"));
        assert!(has_non_drive_uri_scheme("custom+scheme.v1://host"));

        assert!(!has_non_drive_uri_scheme(r"C:\Projects\Demo\src\lib.rs"));
        assert!(!has_non_drive_uri_scheme("C:/Projects/Demo/src/lib.rs"));
        assert!(!has_non_drive_uri_scheme("C:"));
        assert!(!has_non_drive_uri_scheme("/C:/Projects/Demo/src/lib.rs"));
        assert!(!has_non_drive_uri_scheme("./src/main.rs"));
        assert!(!has_non_drive_uri_scheme("src/main.rs:42"));
        assert!(!has_non_drive_uri_scheme("/Users/dev/file.rs"));
    }

    #[test]
    fn classifies_loopback_hosts_across_domain_ipv4_and_ipv6() {
        for host in [
            "localhost",
            "LOCALHOST",
            "127.0.0.1",
            "127.0.0.2",
            "127.255.255.254",
            "::1",
            "[::1]",
            "[0:0:0:0:0:0:0:1]",
        ] {
            assert!(is_loopback_host(host), "expected loopback for {host:?}");
        }

        for host in [
            "",
            "   ",
            "example.com",
            "localhost.localdomain",
            "192.0.2.1",
            "0.0.0.0",
            "[::ffff:127.0.0.1]",
            "[::1",
        ] {
            assert!(
                !is_loopback_host(host),
                "expected non-loopback for {host:?}"
            );
        }
    }
}
