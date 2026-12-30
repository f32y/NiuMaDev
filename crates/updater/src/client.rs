//! HTTP update feed client and streaming SHA-256 verified package downloader.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui_tokio::spawn_blocking;
use nmd_protocol::state::UpdateChannel;
use reqwest::Client;
use reqwest::header::ACCEPT;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::mpsc;
use url::Url;

use crate::manifest::{
    AvailableUpdate, UpdateManifest, UpdatePolicy, feed_url_for_channel, resolve_available_update,
    validate_download_url,
};

/// Timeout for fetching the small JSON update manifest.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

/// Connection timeout when starting a package download.
pub const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Idle read timeout per chunk during package downloads.
pub const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum allowed update manifest payload size (4 MiB).
pub const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;

/// Maximum allowed update package archive size (256 MiB).
pub const MAX_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;

/// Minimum interval between streaming download progress notifications.
pub const PROGRESS_THROTTLE: Duration = Duration::from_millis(250);

const MAX_REDIRECTS: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateDownloadProgress {
    pub percent: f64,
    pub bytes_per_second: f64,
    pub transferred: f64,
    pub total: f64,
}

#[derive(Debug, Error)]
pub enum UpdaterError {
    #[error("{0}")]
    InvalidConfig(String),
    #[error("network request failed: {0}")]
    Network(String),
    #[error("update server returned HTTP {0}")]
    HttpStatus(u16),
    #[error("invalid update manifest: {0}")]
    InvalidManifest(String),
    #[error("download URL rejected: {0}")]
    DisallowedUrl(String),
    #[error("download cancelled")]
    Cancelled,
    #[error("downloaded file size exceeded limit")]
    FileTooLarge,
    #[error("downloaded file size mismatch (expected {expected} bytes, got {actual} bytes)")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("SHA-256 verification failed (expected {expected}, got {actual})")]
    ChecksumMismatch { expected: String, actual: String },
    #[error("file I/O failed: {0}")]
    Io(String),
}

/// Result of checking the update feed for a newer version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckOutcome {
    UpToDate,
    Available(Box<AvailableUpdate>),
}

/// Verified package file written to disk and ready for installation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadOutcome {
    pub archive_path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
}

/// Checks `feed_base_url` for a newer release matching `channel` and `target_key`.
pub async fn check_for_update(
    feed_base_url: &str,
    channel: UpdateChannel,
    current_version: &str,
    target_key: &str,
    policy: &UpdatePolicy,
) -> Result<CheckOutcome, UpdaterError> {
    let feed_url =
        feed_url_for_channel(feed_base_url, channel).map_err(UpdaterError::InvalidConfig)?;

    let client = build_client(
        current_version,
        feed_url.clone(),
        *policy,
        CHECK_TIMEOUT,
        None,
    )?;

    let mut response = client
        .get(feed_url.clone())
        .header(ACCEPT, "application/json")
        .send()
        .await
        .map_err(|err| UpdaterError::Network(err.to_string()))?;
    let status = response.status();

    if !status.is_success() {
        return Err(UpdaterError::HttpStatus(status.as_u16()));
    }

    let mut body = Vec::new();

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| UpdaterError::Network(err.to_string()))?
    {
        if body.len().saturating_add(chunk.len()) > MAX_MANIFEST_BYTES {
            return Err(UpdaterError::InvalidManifest(
                "manifest payload exceeds size limit".to_string(),
            ));
        }

        body.extend_from_slice(&chunk);
    }

    let manifest: UpdateManifest = serde_json::from_slice(&body)
        .map_err(|err| UpdaterError::InvalidManifest(err.to_string()))?;
    let available =
        resolve_available_update(&manifest, current_version, target_key, &feed_url, policy)
            .map_err(UpdaterError::InvalidManifest)?;

    match available {
        Some(update) => Ok(CheckOutcome::Available(Box::new(update))),
        None => Ok(CheckOutcome::UpToDate),
    }
}

/// Downloads `update` into `updates_dir`, verifying URL allowlist, size bounds, and SHA-256.
#[allow(clippy::too_many_arguments)]
pub async fn download_and_verify<F>(
    feed_base_url: &str,
    channel: UpdateChannel,
    current_version: &str,
    update: &AvailableUpdate,
    updates_dir: &Path,
    policy: &UpdatePolicy,
    cancel: Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<DownloadOutcome, UpdaterError>
where
    F: FnMut(UpdateDownloadProgress),
{
    let feed_url =
        feed_url_for_channel(feed_base_url, channel).map_err(UpdaterError::InvalidConfig)?;
    let download_url = validate_download_url(&update.asset.url, &feed_url, policy)
        .map_err(UpdaterError::DisallowedUrl)?;

    if cancel.load(Ordering::Acquire) {
        return Err(UpdaterError::Cancelled);
    }

    let safe_version = sanitize_version_filename(&update.release.version);
    let extension = infer_archive_extension(&download_url);
    let prefix = policy.product_name;
    let final_path = updates_dir.join(format!("{prefix}-{safe_version}{extension}"));
    let part_path = updates_dir.join(format!("{prefix}-{safe_version}{extension}.part"));

    let prepare_dir = updates_dir.to_path_buf();
    let prepare_part = part_path.clone();

    spawn_blocking(move || {
        fs::create_dir_all(&prepare_dir).map_err(|err| UpdaterError::Io(err.to_string()))?;
        let _ = fs::remove_file(&prepare_part);
        Ok::<(), UpdaterError>(())
    })
    .await
    .map_err(|err| UpdaterError::Io(format!("Update prepare task failed: {err}")))??;

    let client = build_client(
        current_version,
        feed_url,
        *policy,
        DOWNLOAD_CONNECT_TIMEOUT,
        Some(DOWNLOAD_READ_TIMEOUT),
    )?;

    let mut response = client
        .get(download_url)
        .send()
        .await
        .map_err(|err| UpdaterError::Network(err.to_string()))?;
    let status = response.status();

    if !status.is_success() {
        return Err(UpdaterError::HttpStatus(status.as_u16()));
    }

    let declared_total = update
        .asset
        .size
        .or_else(|| response.content_length())
        .unwrap_or(0);

    if declared_total > MAX_PACKAGE_BYTES {
        return Err(UpdaterError::FileTooLarge);
    }

    // Offload synchronous file I/O and SHA-256 hashing to a dedicated blocking task with bounded
    // backpressure so large package downloads never block Tokio workers.
    let (chunk_tx, mut chunk_rx) = mpsc::channel(16);
    let writer_part_path = part_path.clone();

    let writer_task = spawn_blocking(move || -> Result<String, UpdaterError> {
        let file =
            File::create(&writer_part_path).map_err(|err| UpdaterError::Io(err.to_string()))?;
        let mut writer = BufWriter::new(file);
        let mut hasher = Sha256::new();

        while let Some(chunk) = chunk_rx.blocking_recv() {
            let slice: &[u8] = AsRef::<[u8]>::as_ref(&chunk);
            writer
                .write_all(slice)
                .map_err(|err| UpdaterError::Io(err.to_string()))?;
            hasher.update(slice);
        }

        writer
            .flush()
            .map_err(|err| UpdaterError::Io(err.to_string()))?;

        Ok(hex::encode(hasher.finalize()))
    });

    let mut transferred: u64 = 0;
    let started = Instant::now();
    let mut last_emit = Instant::now() - PROGRESS_THROTTLE;

    let download_result: Result<(), UpdaterError> = async {
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|err| UpdaterError::Network(err.to_string()))?
        {
            if cancel.load(Ordering::Acquire) {
                return Err(UpdaterError::Cancelled);
            }

            transferred = transferred.saturating_add(chunk.len() as u64);

            if transferred > MAX_PACKAGE_BYTES {
                return Err(UpdaterError::FileTooLarge);
            }
            if chunk_tx.send(chunk).await.is_err() {
                break;
            }

            let now = Instant::now();

            if now.duration_since(last_emit) >= PROGRESS_THROTTLE {
                last_emit = now;
                on_progress(build_progress(
                    transferred,
                    declared_total,
                    started.elapsed(),
                ));
            }
        }

        Ok(())
    }
    .await;

    drop(chunk_tx);

    // Always join the writer task first so the file handle is closed before deleting `part_path`.
    let writer_result = writer_task
        .await
        .map_err(|err| UpdaterError::Io(format!("Update writer task failed: {err}")))
        .and_then(|res| res);

    if let Err(err) = download_result {
        let cleanup_path = part_path.clone();
        let _ = spawn_blocking(move || fs::remove_file(cleanup_path)).await;
        return Err(err);
    }

    let actual_sha256 = match writer_result {
        Ok(digest) => digest,
        Err(err) => {
            let cleanup_path = part_path.clone();
            let _ = spawn_blocking(move || fs::remove_file(cleanup_path)).await;
            return Err(err);
        }
    };

    if let Some(expected_size) = update.asset.size
        && transferred != expected_size
    {
        let cleanup_path = part_path.clone();
        let _ = spawn_blocking(move || fs::remove_file(cleanup_path)).await;
        return Err(UpdaterError::SizeMismatch {
            expected: expected_size,
            actual: transferred,
        });
    }

    let expected_sha256 = update.asset.sha256.trim().to_ascii_lowercase();

    if actual_sha256 != expected_sha256 {
        let cleanup_path = part_path.clone();
        let _ = spawn_blocking(move || fs::remove_file(cleanup_path)).await;
        return Err(UpdaterError::ChecksumMismatch {
            expected: expected_sha256,
            actual: actual_sha256,
        });
    }

    on_progress(build_progress(
        transferred,
        declared_total.max(transferred),
        started.elapsed(),
    ));

    let part_for_rename = part_path.clone();
    let final_for_rename = final_path.clone();

    spawn_blocking(move || {
        if final_for_rename.exists() {
            let _ = fs::remove_file(&final_for_rename);
        }

        fs::rename(&part_for_rename, &final_for_rename).map_err(|err| {
            let _ = fs::remove_file(&part_for_rename);
            UpdaterError::Io(err.to_string())
        })
    })
    .await
    .map_err(|err| UpdaterError::Io(format!("Update finalize task failed: {err}")))??;

    Ok(DownloadOutcome {
        archive_path: final_path,
        sha256: actual_sha256,
        bytes: transferred,
    })
}

fn build_client(
    current_version: &str,
    feed_url: Url,
    policy: UpdatePolicy,
    connect_or_request_timeout: Duration,
    read_timeout: Option<Duration>,
) -> Result<Client, UpdaterError> {
    let user_agent = format!("{}/{current_version}", policy.product_name);

    let redirect_policy = Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }

        match validate_download_url(attempt.url().as_str(), &feed_url, &policy) {
            Ok(_) => attempt.follow(),
            Err(reason) => attempt.error(reason),
        }
    });

    let mut builder = Client::builder()
        .user_agent(user_agent)
        .connect_timeout(connect_or_request_timeout)
        .redirect(redirect_policy);

    if let Some(read) = read_timeout {
        builder = builder.read_timeout(read);
    } else {
        builder = builder.timeout(connect_or_request_timeout);
    }

    builder
        .build()
        .map_err(|err| UpdaterError::Network(err.to_string()))
}

fn build_progress(transferred: u64, total: u64, elapsed: Duration) -> UpdateDownloadProgress {
    let elapsed_secs = elapsed.as_secs_f64();

    let bytes_per_second = if elapsed_secs > 0.001 {
        transferred as f64 / elapsed_secs
    } else {
        0.0
    };

    let percent = if total > 0 {
        ((transferred as f64 / total as f64) * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };

    UpdateDownloadProgress {
        percent,
        bytes_per_second,
        transferred: transferred as f64,
        total: total as f64,
    }
}

fn sanitize_version_filename(version: &str) -> String {
    let cleaned: String = version
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();

    if cleaned.is_empty() {
        "update".to_string()
    } else {
        cleaned
    }
}

fn infer_archive_extension(url: &Url) -> &'static str {
    let lower = url.path().to_ascii_lowercase();

    if lower.ends_with(".appimage") {
        ".AppImage"
    } else if lower.ends_with(".zip") {
        ".zip"
    } else {
        ".bin"
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use std::fs::{self, File};
    #[cfg(windows)]
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use nmd_protocol::state::UpdateChannel;
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    #[cfg(windows)]
    use zip::ZipWriter;
    #[cfg(windows)]
    use zip::write::SimpleFileOptions;

    use super::{CheckOutcome, UpdaterError, check_for_update, download_and_verify};
    use crate::manifest::{UpdatePolicy, WindowsPackageLayout};
    #[cfg(windows)]
    use crate::zip_install::install_zip_package;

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

    async fn spawn_mock_update_server(
        manifest_json: String,
        zip_bytes: Vec<u8>,
        redirect_to_evil: bool,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let manifest_with_origin = manifest_json.replace("{{BASE_URL}}", &base_url);

        tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };

                let manifest_body = manifest_with_origin.clone();
                let payload = zip_bytes.clone();

                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];

                    let Ok(read) = stream.read(&mut buf).await else {
                        return;
                    };

                    let req = String::from_utf8_lossy(&buf[..read]);
                    let first_line = req.lines().next().unwrap_or_default();
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");

                    if path == "/v3/stable.json" {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            manifest_body.len()
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(manifest_body.as_bytes()).await;
                    } else if path == "/download.zip" && redirect_to_evil {
                        let response = "HTTP/1.1 302 Found\r\nLocation: https://evil.example.com/bad.zip\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(response.as_bytes()).await;
                    } else if path == "/download.zip" {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(&payload).await;
                    } else {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }

                    let _ = stream.shutdown().await;
                });
            }
        });

        base_url
    }

    fn build_sample_zip_bytes(exe_content: &[u8]) -> Vec<u8> {
        #[cfg(windows)]
        {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("pkg.zip");
            let file = File::create(&path).unwrap();
            let mut writer = ZipWriter::new(file);

            writer
                .start_file(
                    TEST_POLICY.windows_package.executable_name,
                    SimpleFileOptions::default(),
                )
                .unwrap();

            writer.write_all(exe_content).unwrap();
            writer.finish().unwrap();

            fs::read(&path).unwrap()
        }

        #[cfg(not(windows))]
        {
            exe_content.to_vec()
        }
    }

    #[tokio::test]
    async fn full_check_download_verify_and_install_round_trip() {
        let zip_bytes = build_sample_zip_bytes(b"new-niumadev-exe");
        let sha256 = hex::encode(Sha256::digest(&zip_bytes));

        let manifest = format!(
            r#"{{
                "version": "3.0.1",
                "tag": "v3.0.1",
                "releaseDate": "2026-05-01T12:00:00Z",
                "releaseNotes": "Performance improvements",
                "targets": {{
                    "windows-x86_64": {{
                        "url": "{{{{BASE_URL}}}}/download.zip",
                        "sha256": "{sha256}",
                        "size": {}
                    }}
                }}
            }}"#,
            zip_bytes.len()
        );
        let base_url = spawn_mock_update_server(manifest, zip_bytes, false).await;

        let outcome = check_for_update(
            &base_url,
            UpdateChannel::Stable,
            "3.0.0",
            "windows-x86_64",
            &TEST_POLICY,
        )
        .await
        .expect("check should succeed");

        let CheckOutcome::Available(update) = outcome else {
            panic!("expected Available update");
        };

        assert_eq!(update.release.version, "3.0.1");
        let temp = TempDir::new().unwrap();
        let updates_dir = temp.path().join("updates");
        let mut progress_events = Vec::new();
        let cancel = Arc::new(AtomicBool::new(false));

        let downloaded = download_and_verify(
            &base_url,
            UpdateChannel::Stable,
            "3.0.0",
            &update,
            &updates_dir,
            &TEST_POLICY,
            cancel,
            |progress| progress_events.push(progress),
        )
        .await
        .expect("download should pass SHA-256 verification");

        assert!(downloaded.archive_path.is_file());
        assert_eq!(downloaded.sha256, sha256);
        assert!(!progress_events.is_empty());
        assert_eq!(progress_events.last().unwrap().percent, 100.0);

        #[cfg(windows)]
        {
            let staging_dir = temp.path().join("staging");
            let install_dir = temp.path().join("install");
            fs::create_dir_all(&install_dir).unwrap();

            fs::write(
                install_dir.join(TEST_POLICY.windows_package.executable_name),
                b"old-exe",
            )
            .unwrap();

            install_zip_package(
                &downloaded.archive_path,
                &staging_dir,
                &install_dir,
                &TEST_POLICY.windows_package,
            )
            .expect("install should swap executable");

            assert_eq!(
                fs::read(install_dir.join(TEST_POLICY.windows_package.executable_name)).unwrap(),
                b"new-niumadev-exe"
            );
        }
    }

    #[tokio::test]
    async fn rejects_sha256_mismatch_cancelled_download_and_disallowed_redirect() {
        let zip_bytes = build_sample_zip_bytes(b"payload");
        let wrong_sha = "f".repeat(64);

        let manifest = format!(
            r#"{{
                "version": "3.0.2",
                "targets": {{
                    "windows-x86_64": {{
                        "url": "{{{{BASE_URL}}}}/download.zip",
                        "sha256": "{wrong_sha}",
                        "size": {}
                    }}
                }}
            }}"#,
            zip_bytes.len()
        );
        let base_url = spawn_mock_update_server(manifest.clone(), zip_bytes.clone(), false).await;

        let CheckOutcome::Available(update) = check_for_update(
            &base_url,
            UpdateChannel::Stable,
            "3.0.0",
            "windows-x86_64",
            &TEST_POLICY,
        )
        .await
        .unwrap() else {
            panic!("expected update");
        };

        let temp = TempDir::new().unwrap();

        let err = download_and_verify(
            &base_url,
            UpdateChannel::Stable,
            "3.0.0",
            &update,
            temp.path(),
            &TEST_POLICY,
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(err, UpdaterError::ChecksumMismatch { .. }));

        let cancel = Arc::new(AtomicBool::new(true));
        cancel.store(true, Ordering::Release);

        let cancelled = download_and_verify(
            &base_url,
            UpdateChannel::Stable,
            "3.0.0",
            &update,
            temp.path(),
            &TEST_POLICY,
            cancel,
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(cancelled, UpdaterError::Cancelled));
        let redirect_base = spawn_mock_update_server(manifest, zip_bytes, true).await;

        let CheckOutcome::Available(redirect_update) = check_for_update(
            &redirect_base,
            UpdateChannel::Stable,
            "3.0.0",
            "windows-x86_64",
            &TEST_POLICY,
        )
        .await
        .unwrap() else {
            panic!("expected update");
        };

        let redirect_err = download_and_verify(
            &redirect_base,
            UpdateChannel::Stable,
            "3.0.0",
            &redirect_update,
            temp.path(),
            &TEST_POLICY,
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(redirect_err, UpdaterError::Network(_)));
    }
}
