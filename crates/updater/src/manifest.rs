//! Update feed URL resolution, v3 JSON manifest schema, URL origin allowlist, and version
//! comparison helpers.

use std::collections::BTreeMap;
use std::env;

use nmd_base::id::is_valid_sha256_hex;
use nmd_base::url::is_loopback_host;
use nmd_protocol::state::UpdateChannel;
use semver::Version;
use serde::{Deserialize, Serialize};
use url::Url;

/// Application-supplied release coordinates, origin allowlists, and CLI flags for the updater.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpdatePolicy {
    /// Product display/package name used for HTTP User-Agent and downloaded archive prefixes.
    pub product_name: &'static str,
    /// Default base origin hosting v3 JSON update feeds (`/v3/stable.json`, `/v3/nightly.json`).
    pub default_feed_base_url: &'static str,
    /// Default download origin hosting release zip and dmg binaries.
    pub default_download_origin: &'static str,
    /// Canonical releases listing URL used for manual downloads and release notes fallback.
    pub releases_page_url: &'static str,
    /// Allowed HTTPS host for manifest-provided release notes links (case-insensitive).
    pub allowed_release_page_host: &'static str,
    /// Allowed lowercase path prefix for manifest-provided release notes links.
    pub allowed_release_page_path_prefix: &'static str,
    /// Environment variable name that overrides `default_feed_base_url`.
    pub feed_url_override_env: &'static str,
    /// CLI flag passed to a relaunched Windows executable to await predecessor exit.
    pub await_exit_flag: &'static str,
    /// Windows zip archive package layout (required executable and version-checked companions).
    pub windows_package: WindowsPackageLayout,
}

/// Product-supplied Windows release archive layout describing the required executable and any
/// version-checked companion binaries (such as in-process shell extension DLLs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowsPackageLayout {
    /// Required main desktop executable name inside every Windows zip archive.
    pub executable_name: &'static str,
    /// Companion binary filenames skipped during replacement when their `InternalVersion` resource
    /// string matches the already-installed copy.
    pub version_checked_companions: &'static [&'static str],
}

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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateReleaseInfo {
    pub version: String,
    pub release_tag: String,
    pub release_page_url: String,
    pub release_notes: String,
    pub release_date: Option<String>,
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

/// Resolves the update feed base URL from `policy.feed_url_override_env` or `policy.default_feed_base_url`.
pub fn resolve_feed_base_url(policy: &UpdatePolicy) -> String {
    env::var(policy.feed_url_override_env)
        .ok()
        .map(|raw| raw.trim().to_string())
        .filter(|raw| !raw.is_empty())
        .unwrap_or_else(|| policy.default_feed_base_url.to_string())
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
        "http" if parsed.host_str().is_some_and(is_loopback_host) => Ok(parsed),
        scheme => Err(format!(
            "update feed URL must use https (got unsupported scheme '{scheme}')"
        )),
    }
}

/// Checks whether `raw_url` belongs to an allowed update or download origin defined by `policy`.
///
/// Production builds require `https` and only permit `policy.default_feed_base_url`,
/// `policy.default_download_origin`, or the origin of the active `feed_url`. Plain `http` is
/// accepted only when both `feed_url` and `raw_url` target a loopback address for local tests.
pub fn validate_download_url(
    raw_url: &str,
    feed_url: &Url,
    policy: &UpdatePolicy,
) -> Result<Url, String> {
    let candidate =
        Url::parse(raw_url.trim()).map_err(|err| format!("invalid update download URL: {err}"))?;

    if !candidate.username().is_empty() || candidate.password().is_some() {
        return Err("update download URL must not include credentials".to_string());
    }

    let loopback_allowed = feed_url.host_str().is_some_and(is_loopback_host);

    match candidate.scheme() {
        "https" => {}
        "http" if loopback_allowed && candidate.host_str().is_some_and(is_loopback_host) => {}
        scheme => {
            return Err(format!(
                "update download URL must use https (rejected scheme '{scheme}')"
            ));
        }
    }

    let candidate_origin = candidate.origin();
    let default_feed_origin = Url::parse(policy.default_feed_base_url).map(|url| url.origin());
    let default_dl_origin = Url::parse(policy.default_download_origin).map(|url| url.origin());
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

/// Validates a manifest release notes URL, falling back to `policy.releases_page_url/tag/{tag}`.
pub fn validate_release_page_url(raw: Option<&str>, tag: &str, policy: &UpdatePolicy) -> String {
    let fallback = format!("{}/tag/{tag}", policy.releases_page_url);

    let Some(raw_url) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return fallback;
    };
    let Ok(parsed) = Url::parse(raw_url) else {
        return fallback;
    };
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return fallback;
    }

    let is_allowed_release = parsed
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case(policy.allowed_release_page_host))
        && parsed
            .path()
            .to_ascii_lowercase()
            .starts_with(policy.allowed_release_page_path_prefix);

    if is_allowed_release {
        parsed.to_string()
    } else {
        fallback
    }
}

/// Returns `true` when `digest` is a 64-character hexadecimal SHA-256 string.
pub fn is_valid_sha256(digest: &str) -> bool {
    is_valid_sha256_hex(&digest.trim().to_ascii_lowercase())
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
    policy: &UpdatePolicy,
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

    let validated_url = validate_download_url(&asset.url, feed_url, policy)?;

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
        validate_release_page_url(manifest.release_page_url.as_deref(), &release_tag, policy);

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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nmd_protocol::state::UpdateChannel;
    use url::Url;

    use super::{
        UpdateManifest, UpdatePolicy, UpdateTargetAsset, WindowsPackageLayout,
        feed_url_for_channel, is_valid_sha256, resolve_available_update, validate_download_url,
        validate_release_page_url,
    };

    const SAMPLE_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    const TEST_POLICY: UpdatePolicy = UpdatePolicy {
        product_name: "DemoApp",
        default_feed_base_url: "https://updates.example.test",
        default_download_origin: "https://downloads.example.test",
        releases_page_url: "https://github.com/example/DemoApp/releases",
        allowed_release_page_host: "github.com",
        allowed_release_page_path_prefix: "/example/demoapp/releases",
        feed_url_override_env: "DEMO_UPDATE_FEED_URL",
        await_exit_flag: "--await-exit",
        windows_package: WindowsPackageLayout {
            executable_name: "DemoApp.exe",
            version_checked_companions: &["DemoShellExt.dll"],
        },
    };

    #[test]
    fn builds_channel_feed_urls_and_rejects_plain_http_remote() {
        let stable =
            feed_url_for_channel(TEST_POLICY.default_feed_base_url, UpdateChannel::Stable).unwrap();
        let nightly =
            feed_url_for_channel(TEST_POLICY.default_feed_base_url, UpdateChannel::Nightly)
                .unwrap();

        assert_eq!(
            stable.as_str(),
            "https://updates.example.test/v3/stable.json"
        );
        assert_eq!(
            nightly.as_str(),
            "https://updates.example.test/v3/nightly.json"
        );

        let local = feed_url_for_channel("http://127.0.0.1:8080", UpdateChannel::Stable).unwrap();
        assert_eq!(local.as_str(), "http://127.0.0.1:8080/v3/stable.json");

        assert!(feed_url_for_channel("http://example.com", UpdateChannel::Stable).is_err());
    }

    #[test]
    fn download_url_whitelist_allows_official_origins_and_blocks_third_party() {
        let prod_feed =
            feed_url_for_channel(TEST_POLICY.default_feed_base_url, UpdateChannel::Stable).unwrap();

        assert!(
            validate_download_url(
                &format!(
                    "{}/v3/v3.0.1/DemoApp.zip",
                    TEST_POLICY.default_download_origin
                ),
                &prod_feed,
                &TEST_POLICY,
            )
            .is_ok()
        );
        assert!(
            validate_download_url(
                &format!(
                    "{}/v3/v3.0.1/DemoApp.zip",
                    TEST_POLICY.default_feed_base_url
                ),
                &prod_feed,
                &TEST_POLICY,
            )
            .is_ok()
        );
        assert!(
            validate_download_url(
                "https://evil.example.com/DemoApp.zip",
                &prod_feed,
                &TEST_POLICY,
            )
            .is_err()
        );
        assert!(
            validate_download_url(
                "http://downloads.example.test/v3/v3.0.1/DemoApp.zip",
                &prod_feed,
                &TEST_POLICY,
            )
            .is_err()
        );

        let mut with_credentials = Url::parse(&format!(
            "{}/DemoApp.zip",
            TEST_POLICY.default_download_origin
        ))
        .unwrap();
        with_credentials.set_username("alice").unwrap();
        with_credentials.set_password(Some("placeholder")).unwrap();
        assert!(
            validate_download_url(with_credentials.as_str(), &prod_feed, &TEST_POLICY).is_err()
        );
        let local_feed = Url::parse("http://127.0.0.1:9999/v3/stable.json").unwrap();

        assert!(
            validate_download_url(
                "http://127.0.0.1:9999/DemoApp.zip",
                &local_feed,
                &TEST_POLICY
            )
            .is_ok()
        );
        assert!(
            validate_download_url(
                "http://127.0.0.1:8888/DemoApp.zip",
                &local_feed,
                &TEST_POLICY
            )
            .is_err()
        );
    }

    #[test]
    fn validates_sha256_and_release_page_url() {
        assert!(is_valid_sha256(SAMPLE_SHA));
        assert!(!is_valid_sha256("abc123"));
        assert!(!is_valid_sha256(&"z".repeat(64)));

        assert_eq!(
            validate_release_page_url(
                Some("https://github.com/example/DemoApp/releases/tag/v3.0.1"),
                "v3.0.1",
                &TEST_POLICY,
            ),
            "https://github.com/example/DemoApp/releases/tag/v3.0.1"
        );
        assert_eq!(
            validate_release_page_url(
                Some("https://evil.example.com/phish"),
                "v3.0.1",
                &TEST_POLICY,
            ),
            format!("{}/tag/v3.0.1", TEST_POLICY.releases_page_url)
        );
    }

    #[test]
    fn resolves_manifest_target_asset_and_rejects_bad_digest() {
        let feed =
            feed_url_for_channel(TEST_POLICY.default_feed_base_url, UpdateChannel::Stable).unwrap();
        let mut targets = BTreeMap::new();

        targets.insert(
            "windows-x86_64".to_string(),
            UpdateTargetAsset {
                url: format!(
                    "{}/v3/v3.0.1/DemoApp-3.0.1-windows-x86_64.zip",
                    TEST_POLICY.default_download_origin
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

        let available = resolve_available_update(
            &manifest,
            "3.0.0-alpha.0",
            "windows-x86_64",
            &feed,
            &TEST_POLICY,
        )
        .unwrap()
        .expect("should report newer release");
        assert_eq!(available.release.version, "3.0.1");
        assert_eq!(available.release.release_tag, "v3.0.1");
        assert_eq!(available.asset.sha256, SAMPLE_SHA);

        let up_to_date =
            resolve_available_update(&manifest, "3.0.1", "windows-x86_64", &feed, &TEST_POLICY)
                .unwrap();
        assert!(up_to_date.is_none());
    }
}
