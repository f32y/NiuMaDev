//! Shared authentication-error text classification composed across agent drivers and quota probes.

use crate::normalize_common::contains_any_ascii_ci;

const COMMON_AUTH_ERROR_NEEDLES: &[&str] = &[
    "unauthorized",
    "unauthenticated",
    "not authenticated",
    "not logged in",
    "not signed in",
    "login required",
    "auth required",
    "authentication required",
    "authentication failed",
    "authentication_failed",
    "auth failed",
    "invalid api key",
    "invalid_api_key",
    "token expired",
    "missing bearer",
    "please sign in",
    "please log in",
    "no active credentials",
];

/// Returns whether `text` matches a provider-agnostic authentication or credential failure phrase.
pub fn is_common_auth_error(text: &str) -> bool {
    contains_any_ascii_ci(text, COMMON_AUTH_ERROR_NEEDLES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_common_auth_failures_case_insensitively() {
        for sample in [
            "HTTP 401 Unauthorized",
            "User is NOT LOGGED IN",
            "Invalid API key provided",
            "error: invalid_api_key",
            "OAuth token expired, please sign in again",
            "Authentication Failed: missing bearer token",
            "No active credentials found",
        ] {
            assert!(
                is_common_auth_error(sample),
                "expected auth classification for {sample:?}"
            );
        }
    }

    #[test]
    fn avoids_false_positives_on_unrelated_errors() {
        for sample in [
            "",
            "   ",
            "file not found at line 401",
            "process exited with status 1",
            "rate limit exceeded",
            "request timed out after 30s",
        ] {
            assert!(
                !is_common_auth_error(sample),
                "unexpected auth classification for {sample:?}"
            );
        }
    }
}
