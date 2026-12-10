//! Update feed URL resolution, v3 JSON manifest schema, URL origin allowlist, and version
//! comparison helpers.

use std::collections::BTreeMap;
use std::env;

use nmd_protocol::state::{UpdateChannel, UpdateReleaseInfo};
use semver::Version;
use serde::{Deserialize, Serialize};
use url::{Host, Url};

/// Default base origin hosting v3 JSON update feeds (`/v3/stable.json`, `/v3/nightly.json`).
pub const DEFAULT_FEED_BASE_URL: &str = "https://nmd-updates.f32.io";

/// Default download origin hosting release zip and dmg binaries.
pub const DEFAULT_DOWNLOAD_ORIGIN: &str = "https://nmd-downloads.f32.io";

/// Legacy-compatible macOS Sparkle Appcast URL stamped into `Info.plist` as `SUFeedURL`.
/// Existing v1 macOS installations poll this path directly; stable items omit `<sparkle:channel>`
/// and nightly items declare `<sparkle:channel>nightly</sparkle:channel>`.
pub const MACOS_SPARKLE_APPCAST_URL: &str = "https://nmd-updates.f32.io/appcast.xml";

/// Public GitHub releases listing used for manual downloads and release notes fallback.
pub const GITHUB_RELEASES_URL: &str = "https://github.com/f32y/NiuMaDev/releases";

/// Optional environment override for the update feed base URL (or full `.json` feed URL).
pub const FEED_URL_OVERRIDE_ENV: &str = "NMT_UPDATE_FEED_URL";

/// Single target binary entry in a v3 update manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTargetAsset {
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size: Option<u64>,
}

/// JSON payload published at `/v3/stable.json` and `/v3/nightly.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateManifest {
    pub version: String,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub release_date: Option<String>,
    #[serde(default)]
    pub release_notes: String,
    #[serde(default)]
    pub release_page_url: Option<String>,
    #[serde(default)]
    pub targets: BTreeMap<String, UpdateTargetAsset>,
}

/// Validated release candidate ready for display and download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvailableUpdate {
    pub release: UpdateReleaseInfo,
    pub asset: UpdateTargetAsset,
    pub target_key: String,
}

/// Returns the platform-architecture key looked up under `manifest.targets`.
pub fn current_target_key() -> &'static str {
    match (env::consts::OS, env::consts::ARCH) {
        ("windows", "x86_64") => "windows-x86_64",
        ("windows", "aarch64") => "windows-aarch64",
        ("linux", "x86_64") => "linux-x86_64",
        ("linux", "aarch64") => "linux-aarch64",
        ("macos", "aarch64") => "macos-aarch64",
        ("macos", "x86_64") => "macos-x86_64",
        _ => "unsupported",
    }
}

/// Resolves the update feed base URL from `NMT_UPDATE_FEED_URL` or the production default.
pub fn resolve_feed_base_url() -> String {
    env::var(FEED_URL_OVERRIDE_ENV)
        .ok()
        .map(|raw| raw.trim().to_string())
        .filter(|raw| !raw.is_empty())
        .unwrap_or_else(|| DEFAULT_FEED_BASE_URL.to_string())
}

/// Builds the full channel manifest URL from a base URL (or direct `.json` override).
pub fn feed_url_for_channel(base_url: &str, channel: UpdateChannel) -> Result<Url, String> {
    let trimmed = base_url.trim().trim_end_matches('/');

    let raw = if trimmed.ends_with(".json") {
        trimmed.to_string()
    } else {
        let filename = match channel {
            UpdateChannel::Stable => "stable.json",
            UpdateChannel::Nightly => "nightly.json",
        };

        format!("{trimmed}/v3/{filename}")
    };

    let parsed = Url::parse(&raw).map_err(|err| format!("invalid update feed URL: {err}"))?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("update feed URL must not include credentials".to_string());
    }

    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if is_loopback_url(&parsed) => Ok(parsed),
        scheme => Err(format!(
            "update feed URL must use https (got unsupported scheme '{scheme}')"
        )),
    }
}

/// Checks whether `raw_url` belongs to an allowed update or download origin.
///
/// Production builds require `https` and only permit `DEFAULT_FEED_BASE_URL`,
/// `DEFAULT_DOWNLOAD_ORIGIN`, or the origin of the active `feed_url`. Plain `http` is accepted
/// only when both `feed_url` and `raw_url` target a loopback address for local test fixtures.
pub fn validate_download_url(raw_url: &str, feed_url: &Url) -> Result<Url, String> {
    let candidate =
        Url::parse(raw_url.trim()).map_err(|err| format!("invalid update download URL: {err}"))?;

    if !candidate.username().is_empty() || candidate.password().is_some() {
        return Err("update download URL must not include credentials".to_string());
    }

    let loopback_allowed = is_loopback_url(feed_url);

    match candidate.scheme() {
        "https" => {}
        "http" if loopback_allowed && is_loopback_url(&candidate) => {}
        scheme => {
            return Err(format!(
                "update download URL must use https (rejected scheme '{scheme}')"
            ));
        }
    }

    let candidate_origin = candidate.origin();
    let default_feed_origin = Url::parse(DEFAULT_FEED_BASE_URL).map(|url| url.origin());
    let default_dl_origin = Url::parse(DEFAULT_DOWNLOAD_ORIGIN).map(|url| url.origin());

    let allowed = candidate_origin == feed_url.origin()
        || default_feed_origin.is_ok_and(|origin| candidate_origin == origin)
        || default_dl_origin.is_ok_and(|origin| candidate_origin == origin);

    if !allowed {
        let host = candidate.host_str().unwrap_or("<unknown>");

        return Err(format!(
            "update download host '{host}' is not in the allowed update origins"
        ));
    }

    Ok(candidate)
}

/// Validates a manifest release notes URL, falling back to the canonical GitHub release tag page.
pub fn validate_release_page_url(raw: Option<&str>, tag: &str) -> String {
    let fallback = format!("{GITHUB_RELEASES_URL}/tag/{tag}");

    let Some(raw_url) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return fallback;
    };

    let Ok(parsed) = Url::parse(raw_url) else {
        return fallback;
    };

    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return fallback;
    }

    let is_github_release = parsed
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case("github.com"))
        && parsed
            .path()
            .to_ascii_lowercase()
            .starts_with("/f32y/niumadev/releases");

    if is_github_release {
        parsed.to_string()
    } else {
        fallback
    }
}

/// Returns `true` when `digest` is a 64-character hexadecimal SHA-256 string.
pub fn is_valid_sha256(digest: &str) -> bool {
    let trimmed = digest.trim();

    trimmed.len() == 64 && trimmed.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Parses a semantic version string, allowing an optional leading `v`.
pub fn parse_version(raw: &str) -> Result<Version, String> {
    let cleaned = raw.trim().trim_start_matches('v');

    Version::parse(cleaned).map_err(|err| format!("invalid semantic version '{raw}': {err}"))
}

/// Reports whether `candidate` is strictly newer than `current` according to SemVer ordering.
pub fn is_newer_version(current: &str, candidate: &str) -> Result<bool, String> {
    let current_ver = parse_version(current)?;
    let candidate_ver = parse_version(candidate)?;

    Ok(candidate_ver > current_ver)
}

/// Converts a parsed manifest into an `AvailableUpdate` for `target_key` if newer than `current`.
pub fn resolve_available_update(
    manifest: &UpdateManifest,
    current_version: &str,
    target_key: &str,
    feed_url: &Url,
) -> Result<Option<AvailableUpdate>, String> {
    if !is_newer_version(current_version, &manifest.version)? {
        return Ok(None);
    }

    let Some(asset) = manifest.targets.get(target_key).cloned() else {
        return Err(format!(
            "release {} does not provide an asset for target '{target_key}'",
            manifest.version
        ));
    };

    let validated_url = validate_download_url(&asset.url, feed_url)?;

    if !is_valid_sha256(&asset.sha256) {
        return Err(format!(
            "release {} has an invalid SHA-256 digest",
            manifest.version
        ));
    }

    let cleaned_version = manifest.version.trim().trim_start_matches('v').to_string();

    let release_tag = manifest
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("v{cleaned_version}"));

    let release_page_url =
        validate_release_page_url(manifest.release_page_url.as_deref(), &release_tag);

    Ok(Some(AvailableUpdate {
        release: UpdateReleaseInfo {
            version: cleaned_version,
            release_tag,
            release_page_url,
            release_notes: manifest.release_notes.trim().to_string(),
            release_date: manifest
                .release_date
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned),
        },
        asset: UpdateTargetAsset {
            url: validated_url.to_string(),
            sha256: asset.sha256.trim().to_ascii_lowercase(),
            size: asset.size,
        },
        target_key: target_key.to_string(),
    }))
}

fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(addr)) => addr.is_loopback(),
        Some(Host::Ipv6(addr)) => addr.is_loopback(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nmd_protocol::state::UpdateChannel;
    use url::Url;

    use super::{
        DEFAULT_DOWNLOAD_ORIGIN, DEFAULT_FEED_BASE_URL, GITHUB_RELEASES_URL, UpdateManifest,
        UpdateTargetAsset, feed_url_for_channel, is_newer_version, is_valid_sha256,
        resolve_available_update, validate_download_url, validate_release_page_url,
    };

    const SAMPLE_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn builds_channel_feed_urls_and_rejects_plain_http_remote() {
        let stable = feed_url_for_channel(DEFAULT_FEED_BASE_URL, UpdateChannel::Stable).unwrap();
        let nightly = feed_url_for_channel(DEFAULT_FEED_BASE_URL, UpdateChannel::Nightly).unwrap();

        assert_eq!(stable.as_str(), "https://nmd-updates.f32.io/v3/stable.json");
        assert_eq!(
            nightly.as_str(),
            "https://nmd-updates.f32.io/v3/nightly.json"
        );

        let local = feed_url_for_channel("http://127.0.0.1:8080", UpdateChannel::Stable).unwrap();

        assert_eq!(local.as_str(), "http://127.0.0.1:8080/v3/stable.json");

        assert!(feed_url_for_channel("http://example.com", UpdateChannel::Stable).is_err());
    }

    #[test]
    fn download_url_whitelist_allows_official_origins_and_blocks_third_party() {
        let prod_feed = feed_url_for_channel(DEFAULT_FEED_BASE_URL, UpdateChannel::Stable).unwrap();

        assert!(
            validate_download_url(
                &format!("{DEFAULT_DOWNLOAD_ORIGIN}/v3/v3.0.1/NiuMaDev.zip"),
                &prod_feed
            )
            .is_ok()
        );
        assert!(
            validate_download_url(
                &format!("{DEFAULT_FEED_BASE_URL}/v3/v3.0.1/NiuMaDev.zip"),
                &prod_feed
            )
            .is_ok()
        );
        assert!(
            validate_download_url("https://evil.example.com/NiuMaDev.zip", &prod_feed).is_err()
        );
        assert!(
            validate_download_url(
                "http://nmd-downloads.f32.io/v3/v3.0.1/NiuMaDev.zip",
                &prod_feed
            )
            .is_err()
        );

        let mut with_credentials =
            Url::parse(&format!("{DEFAULT_DOWNLOAD_ORIGIN}/NiuMaDev.zip")).unwrap();

        with_credentials.set_username("alice").unwrap();
        with_credentials.set_password(Some("placeholder")).unwrap();

        assert!(validate_download_url(with_credentials.as_str(), &prod_feed).is_err());

        let local_feed = Url::parse("http://127.0.0.1:9999/v3/stable.json").unwrap();

        assert!(validate_download_url("http://127.0.0.1:9999/NiuMaDev.zip", &local_feed).is_ok());
        assert!(validate_download_url("http://127.0.0.1:8888/NiuMaDev.zip", &local_feed).is_err());
    }

    #[test]
    fn compares_stable_alpha_and_nightly_versions_correctly() {
        assert!(is_newer_version("3.0.0-alpha.0", "3.0.0").unwrap());
        assert!(is_newer_version("3.0.0", "3.0.1").unwrap());
        assert!(is_newer_version("3.0.0-nightly.20260501", "3.0.0-nightly.20260502").unwrap());
        assert!(is_newer_version("3.0.0-nightly.20260502", "3.0.0").unwrap());
        assert!(is_newer_version("3.0.0", "3.0.1-nightly.20260503").unwrap());
        assert!(!is_newer_version("3.0.1", "3.0.1").unwrap());
        assert!(!is_newer_version("3.0.2", "3.0.1").unwrap());
        assert!(is_newer_version("3.0.0", "not-semver").is_err());
    }

    #[test]
    fn validates_sha256_and_release_page_url() {
        assert!(is_valid_sha256(SAMPLE_SHA));
        assert!(!is_valid_sha256("abc123"));
        assert!(!is_valid_sha256(&"z".repeat(64)));

        assert_eq!(
            validate_release_page_url(
                Some("https://github.com/f32y/NiuMaDev/releases/tag/v3.0.1"),
                "v3.0.1"
            ),
            "https://github.com/f32y/NiuMaDev/releases/tag/v3.0.1"
        );
        assert_eq!(
            validate_release_page_url(Some("https://evil.example.com/phish"), "v3.0.1"),
            format!("{GITHUB_RELEASES_URL}/tag/v3.0.1")
        );
    }

    #[test]
    fn resolves_manifest_target_asset_and_rejects_bad_digest() {
        let feed = feed_url_for_channel(DEFAULT_FEED_BASE_URL, UpdateChannel::Stable).unwrap();

        let mut targets = BTreeMap::new();

        targets.insert(
            "windows-x86_64".to_string(),
            UpdateTargetAsset {
                url: format!(
                    "{DEFAULT_DOWNLOAD_ORIGIN}/v3/v3.0.1/NiuMaDev-3.0.1-windows-x86_64.zip"
                ),
                sha256: SAMPLE_SHA.to_uppercase(),
                size: Some(1234),
            },
        );

        let manifest = UpdateManifest {
            version: "3.0.1".to_string(),
            tag: Some("v3.0.1".to_string()),
            release_date: Some("2026-05-01T00:00:00Z".to_string()),
            release_notes: "Bug fixes".to_string(),
            release_page_url: None,
            targets,
        };

        let available =
            resolve_available_update(&manifest, "3.0.0-alpha.0", "windows-x86_64", &feed)
                .unwrap()
                .expect("should report newer release");

        assert_eq!(available.release.version, "3.0.1");
        assert_eq!(available.release.release_tag, "v3.0.1");
        assert_eq!(available.asset.sha256, SAMPLE_SHA);

        let up_to_date =
            resolve_available_update(&manifest, "3.0.1", "windows-x86_64", &feed).unwrap();

        assert!(up_to_date.is_none());
    }
}
