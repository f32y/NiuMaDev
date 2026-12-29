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
