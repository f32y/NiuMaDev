//! Sandboxed workspace filesystem RPC handlers (`FsListDir`, `FsStat`, `FsReadText`,
//! `FsWriteText`, `FsMkdir`, `FsRename`, `FsDelete`).

use std::cmp::Ordering;
use std::fs;
use std::io::{Error as IoError, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use gpui_tokio::run_blocking;
use nmd_base::id::WorkspaceId;
use nmd_platform::fs::{
    AtomicWriteOptions, move_to_trash, open_regular_file_no_follow_allow_empty,
    write_file_atomically,
};
use nmd_remote_core::protocol::{
    RemoteError, RemoteErrorCode, RemoteFsEntry, RemoteFsEntryKind, RemoteFsListPayload,
    RemoteFsReadTextPayload, RemoteFsWriteTextResult,
};
use nmd_storage::utils::sha256_hex;
use serde_json::Value;

use crate::host_service::RemoteHostService;
use crate::host_service::rpc::{ok_response, to_json_value};

const DEFAULT_DIR_ENTRIES: usize = 200;
const MAX_DIR_ENTRIES: usize = 1_000;
const MAX_DIR_SCAN_ENTRIES: usize = 10_000;
const DEFAULT_TEXT_READ_BYTES: usize = 128 * 1024;
const MAX_TEXT_READ_BYTES: usize = 4 * 1024 * 1024;
const MAX_TEXT_WRITE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(super) struct ResolvedWorkspacePath {
    pub(super) target: PathBuf,
    pub(super) relative_path: String,
}

/// Resolves `relative` strictly inside `root`, rejecting traversal (`..`), absolute paths,
/// and any symlink along the path or at the leaf.
pub(super) fn resolve_workspace_path(
    root: &Path,
    relative: &str,
    must_exist: bool,
) -> Result<ResolvedWorkspacePath, RemoteError> {
    if relative.contains('\0') {
        return Err(RemoteError::new(
            RemoteErrorCode::BadRequest,
            "Path contains invalid NUL byte",
        ));
    }

    let canonical_root = fs::canonicalize(root).map_err(|err| {
        RemoteError::new(
            RemoteErrorCode::NotFound,
            format!("Workspace root unavailable: {err}"),
        )
    })?;

    let normalized_input = relative.trim().replace('\\', "/");
    let trimmed = normalized_input.trim_matches('/');

    if trimmed.is_empty() || trimmed == "." {
        return Ok(ResolvedWorkspacePath {
            target: canonical_root,
            relative_path: String::new(),
        });
    }

    let mut clean_segments: Vec<String> = Vec::new();
    let mut current = canonical_root.clone();

    for component in Path::new(trimmed).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                let Some(part_str) = part.to_str() else {
                    return Err(RemoteError::new(
                        RemoteErrorCode::BadRequest,
                        "Path contains non-UTF-8 segment",
                    ));
                };

                if part_str.is_empty() {
                    continue;
                }

                current.push(part_str);

                match fs::symlink_metadata(&current) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(RemoteError::new(
                                RemoteErrorCode::Forbidden,
                                "Symlinks are not permitted in remote workspace file operations",
                            ));
                        }

                        let canonical_step = fs::canonicalize(&current).map_err(|err| {
                            RemoteError::new(RemoteErrorCode::Forbidden, err.to_string())
                        })?;

                        if !canonical_step.starts_with(&canonical_root) {
                            return Err(RemoteError::new(
                                RemoteErrorCode::Forbidden,
                                "Path escapes workspace root",
                            ));
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {
                        if must_exist {
                            return Err(RemoteError::new(
                                RemoteErrorCode::NotFound,
                                "Path not found",
                            ));
                        }
                    }
                    Err(err) => {
                        return Err(RemoteError::new(
                            RemoteErrorCode::Internal,
                            format!("Path metadata check failed: {err}"),
                        ));
                    }
                }

                clean_segments.push(part_str.to_string());
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(RemoteError::new(
                    RemoteErrorCode::Forbidden,
                    "Path escapes workspace root",
                ));
            }
        }
    }

    if must_exist && !current.exists() {
        return Err(RemoteError::new(
            RemoteErrorCode::NotFound,
            "Path not found",
        ));
    }

    Ok(ResolvedWorkspacePath {
        target: current,
        relative_path: clean_segments.join("/"),
    })
}

fn metadata_to_fs_entry(name: String, relative_path: String, meta: &fs::Metadata) -> RemoteFsEntry {
    let ft = meta.file_type();

    let kind = if ft.is_symlink() {
        RemoteFsEntryKind::Symlink
    } else if ft.is_dir() {
        RemoteFsEntryKind::Directory
    } else if ft.is_file() {
        RemoteFsEntryKind::File
    } else {
        RemoteFsEntryKind::Other
    };

    let modified_at_ms = meta
        .modified()
        .ok()
        .and_then(|ts| ts.duration_since(UNIX_EPOCH).ok())
        .map(|dur| dur.as_millis() as u64);

    let byte_length = if kind == RemoteFsEntryKind::File {
        meta.len()
    } else {
        0
    };

    RemoteFsEntry {
        name,
        relative_path,
        kind,
        byte_length,
        modified_at_ms,
        readonly: meta.permissions().readonly(),
    }
}

fn map_fs_io_err(err: IoError) -> RemoteError {
    let code = match err.kind() {
        ErrorKind::NotFound => RemoteErrorCode::NotFound,
        ErrorKind::PermissionDenied => RemoteErrorCode::Forbidden,
        ErrorKind::AlreadyExists => RemoteErrorCode::Conflict,
        ErrorKind::InvalidInput => RemoteErrorCode::BadRequest,
        _ => RemoteErrorCode::Internal,
    };

    RemoteError::new(code, err.to_string())
}

impl RemoteHostService {
    pub(super) async fn resolve_workspace_root(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<PathBuf, RemoteError> {
        let workspace = self.resolve_workspace(workspace_id).await?;
        Ok(PathBuf::from(workspace.root_path))
    }

    pub(super) async fn rpc_fs_list_dir(
        &self,
        workspace_id: WorkspaceId,
        relative_path: Option<String>,
        show_hidden: Option<bool>,
        offset: Option<u32>,
        limit: Option<u32>,
    ) -> Result<Value, RemoteError> {
        let root = self.resolve_workspace_root(&workspace_id).await?;
        let rel = relative_path.unwrap_or_default();
        let include_hidden = show_hidden.unwrap_or(false);
        let page_offset = offset.unwrap_or(0) as usize;
        let page_limit = limit
            .map(|n| (n as usize).clamp(1, MAX_DIR_ENTRIES))
            .unwrap_or(DEFAULT_DIR_ENTRIES);

        let payload = run_blocking(move || -> Result<RemoteFsListPayload, RemoteError> {
            let resolved = resolve_workspace_path(&root, &rel, true)?;

            if !resolved.target.is_dir() {
                return Err(RemoteError::new(
                    RemoteErrorCode::BadRequest,
                    "Path is not a directory",
                ));
            }

            let read_dir = fs::read_dir(&resolved.target).map_err(map_fs_io_err)?;
            let mut entries = Vec::new();
            let mut scan_truncated = false;

            for item in read_dir {
                let Ok(dir_entry) = item else {
                    continue;
                };

                let name = dir_entry.file_name().to_string_lossy().into_owned();

                if !include_hidden && name.starts_with('.') {
                    continue;
                }

                let Ok(meta) = fs::symlink_metadata(dir_entry.path()) else {
                    continue;
                };

                let entry_rel = if resolved.relative_path.is_empty() {
                    name.clone()
                } else {
                    format!("{}/{name}", resolved.relative_path)
                };

                entries.push(metadata_to_fs_entry(name, entry_rel, &meta));

                if entries.len() >= MAX_DIR_SCAN_ENTRIES {
                    scan_truncated = true;
                    break;
                }
            }

            entries.sort_by(|lhs, rhs| {
                let lhs_dir = lhs.kind == RemoteFsEntryKind::Directory;
                let rhs_dir = rhs.kind == RemoteFsEntryKind::Directory;

                match rhs_dir.cmp(&lhs_dir) {
                    Ordering::Equal => lhs
                        .name
                        .to_ascii_lowercase()
                        .cmp(&rhs.name.to_ascii_lowercase())
                        .then_with(|| lhs.name.cmp(&rhs.name)),
                    other => other,
                }
            });

            let total_entries = entries.len().min(u32::MAX as usize) as u32;
            let end = page_offset.saturating_add(page_limit).min(entries.len());

            let page_entries = if page_offset < entries.len() {
                entries[page_offset..end].to_vec()
            } else {
                Vec::new()
            };

            let next_offset = (end < entries.len()).then_some(end as u32);
            let truncated = scan_truncated || next_offset.is_some();

            Ok(RemoteFsListPayload {
                workspace_id,
                relative_path: resolved.relative_path,
                entries: page_entries,
                truncated,
                total_entries,
                next_offset,
            })
        })
        .await
        .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))??;

        to_json_value(payload)
    }

    pub(super) async fn rpc_fs_stat(
        &self,
        workspace_id: WorkspaceId,
        relative_path: String,
    ) -> Result<Value, RemoteError> {
        let root = self.resolve_workspace_root(&workspace_id).await?;

        let entry = run_blocking(move || -> Result<RemoteFsEntry, RemoteError> {
            let resolved = resolve_workspace_path(&root, &relative_path, true)?;
            let meta = fs::symlink_metadata(&resolved.target).map_err(map_fs_io_err)?;

            let name = resolved
                .target
                .file_name()
                .map(|part| part.to_string_lossy().into_owned())
                .unwrap_or_default();

            Ok(metadata_to_fs_entry(name, resolved.relative_path, &meta))
        })
        .await
        .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))??;

        to_json_value(entry)
    }

    pub(super) async fn rpc_fs_read_text(
        &self,
        workspace_id: WorkspaceId,
        relative_path: String,
        max_bytes: Option<u32>,
        offset_bytes: Option<u64>,
    ) -> Result<Value, RemoteError> {
        let root = self.resolve_workspace_root(&workspace_id).await?;
        let limit = max_bytes
            .map(|val| (val as usize).clamp(1, MAX_TEXT_READ_BYTES))
            .unwrap_or(DEFAULT_TEXT_READ_BYTES);
        let offset = offset_bytes.unwrap_or(0);

        let payload = run_blocking(move || -> Result<RemoteFsReadTextPayload, RemoteError> {
            let resolved = resolve_workspace_path(&root, &relative_path, true)?;
            let (mut file, meta) =
                open_regular_file_no_follow_allow_empty(&resolved.target).map_err(map_fs_io_err)?;
            let total_len = meta.len();

            if offset >= total_len {
                return Ok(RemoteFsReadTextPayload {
                    relative_path: resolved.relative_path,
                    text: String::new(),
                    byte_length: total_len,
                    sha256: sha256_hex(b""),
                    truncated: false,
                    offset_bytes: offset,
                    next_offset_bytes: None,
                });
            }

            if offset > 0 {
                file.seek(SeekFrom::Start(offset)).map_err(map_fs_io_err)?;
            }

            let remaining = total_len.saturating_sub(offset) as usize;
            let mut buf = Vec::with_capacity(remaining.min(limit + 1));
            file.by_ref()
                .take((limit as u64) + 1)
                .read_to_end(&mut buf)
                .map_err(map_fs_io_err)?;

            let truncated = buf.len() > limit;

            if truncated {
                buf.truncate(limit);
            }

            if buf.contains(&0) {
                return Err(RemoteError::new(
                    RemoteErrorCode::BadRequest,
                    "Binary files cannot be opened as text; use file transfer instead",
                ));
            }

            let text = match String::from_utf8(buf) {
                Ok(text) => text,
                Err(err) if truncated => {
                    let valid_up_to = err.utf8_error().valid_up_to();
                    let bytes = err.into_bytes();

                    if valid_up_to == 0 {
                        return Err(RemoteError::new(
                            RemoteErrorCode::BadRequest,
                            "File is not valid UTF-8 text; use file transfer instead",
                        ));
                    }

                    String::from_utf8(bytes[..valid_up_to].to_vec()).map_err(|_| {
                        RemoteError::new(
                            RemoteErrorCode::BadRequest,
                            "File is not valid UTF-8 text; use file transfer instead",
                        )
                    })?
                }
                Err(_) => {
                    return Err(RemoteError::new(
                        RemoteErrorCode::BadRequest,
                        "File is not valid UTF-8 text; use file transfer instead",
                    ));
                }
            };

            let sha256 = sha256_hex(text.as_bytes());
            let end_offset = offset.saturating_add(text.len() as u64);
            let next_offset_bytes = (end_offset < total_len).then_some(end_offset);

            Ok(RemoteFsReadTextPayload {
                relative_path: resolved.relative_path,
                text,
                byte_length: total_len,
                sha256,
                truncated: truncated || next_offset_bytes.is_some(),
                offset_bytes: offset,
                next_offset_bytes,
            })
        })
        .await
        .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))??;

        to_json_value(payload)
    }

    pub(super) async fn rpc_fs_write_text(
        &self,
        workspace_id: WorkspaceId,
        relative_path: String,
        content: String,
        expected_sha256: Option<String>,
    ) -> Result<Value, RemoteError> {
        if content.len() > MAX_TEXT_WRITE_BYTES {
            return Err(RemoteError::new(
                RemoteErrorCode::BadRequest,
                "Text content exceeds 4 MiB limit; use streaming file upload instead",
            ));
        }

        let root = self.resolve_workspace_root(&workspace_id).await?;

        let result = run_blocking(move || -> Result<RemoteFsWriteTextResult, RemoteError> {
            let resolved = resolve_workspace_path(&root, &relative_path, false)?;

            if resolved.relative_path.is_empty() {
                return Err(RemoteError::new(
                    RemoteErrorCode::BadRequest,
                    "Cannot write directly to workspace root directory",
                ));
            }

            if let Some(expected) = expected_sha256.as_deref() {
                if resolved.target.exists() {
                    let (mut existing, _) =
                        open_regular_file_no_follow_allow_empty(&resolved.target)
                            .map_err(map_fs_io_err)?;
                    let mut current_bytes = Vec::new();
                    existing
                        .read_to_end(&mut current_bytes)
                        .map_err(map_fs_io_err)?;
                    let current_hash = sha256_hex(&current_bytes);

                    if !current_hash.eq_ignore_ascii_case(expected.trim()) {
                        return Err(RemoteError::new(
                            RemoteErrorCode::Conflict,
                            "File changed on disk since last read",
                        ));
                    }
                } else if !expected.trim().is_empty() {
                    return Err(RemoteError::new(
                        RemoteErrorCode::Conflict,
                        "Expected existing file was deleted on disk",
                    ));
                }
            }

            let bytes = content.as_bytes();
            let sha256 = sha256_hex(bytes);

            write_file_atomically(
                &resolved.target,
                bytes,
                AtomicWriteOptions {
                    create_parents: true,
                    mode_0600: false,
                    sync_all: false,
                    retry_remove_on_rename_err: true,
                },
            )
            .map_err(map_fs_io_err)?;

            Ok(RemoteFsWriteTextResult {
                relative_path: resolved.relative_path,
                byte_length: bytes.len() as u64,
                sha256,
            })
        })
        .await
        .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))??;

        to_json_value(result)
    }

    pub(super) async fn rpc_fs_mkdir(
        &self,
        workspace_id: WorkspaceId,
        relative_path: String,
    ) -> Result<Value, RemoteError> {
        let root = self.resolve_workspace_root(&workspace_id).await?;

        run_blocking(move || -> Result<(), RemoteError> {
            let resolved = resolve_workspace_path(&root, &relative_path, false)?;

            if resolved.relative_path.is_empty() {
                return Err(RemoteError::new(
                    RemoteErrorCode::BadRequest,
                    "Directory path must not be empty",
                ));
            }

            fs::create_dir_all(&resolved.target).map_err(map_fs_io_err)
        })
        .await
        .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))??;

        ok_response()
    }

    pub(super) async fn rpc_fs_rename(
        &self,
        workspace_id: WorkspaceId,
        from_path: String,
        to_path: String,
    ) -> Result<Value, RemoteError> {
        let root = self.resolve_workspace_root(&workspace_id).await?;

        run_blocking(move || -> Result<(), RemoteError> {
            let src = resolve_workspace_path(&root, &from_path, true)?;
            let dst = resolve_workspace_path(&root, &to_path, false)?;

            if src.relative_path.is_empty() || dst.relative_path.is_empty() {
                return Err(RemoteError::new(
                    RemoteErrorCode::Forbidden,
                    "Cannot rename workspace root directory",
                ));
            }

            if let Some(parent) = dst.target.parent()
                && !parent.exists()
            {
                fs::create_dir_all(parent).map_err(map_fs_io_err)?;
            }

            fs::rename(&src.target, &dst.target).map_err(map_fs_io_err)
        })
        .await
        .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))??;

        ok_response()
    }

    pub(super) async fn rpc_fs_delete(
        &self,
        workspace_id: WorkspaceId,
        relative_path: String,
        permanent: Option<bool>,
    ) -> Result<Value, RemoteError> {
        let root = self.resolve_workspace_root(&workspace_id).await?;
        let hard_delete = permanent.unwrap_or(false);

        run_blocking(move || -> Result<(), RemoteError> {
            let resolved = resolve_workspace_path(&root, &relative_path, true)?;

            if resolved.relative_path.is_empty() {
                return Err(RemoteError::new(
                    RemoteErrorCode::Forbidden,
                    "Cannot delete workspace root directory",
                ));
            }

            if hard_delete {
                let meta = fs::symlink_metadata(&resolved.target).map_err(map_fs_io_err)?;

                if meta.is_dir() {
                    fs::remove_dir_all(&resolved.target).map_err(map_fs_io_err)
                } else {
                    fs::remove_file(&resolved.target).map_err(map_fs_io_err)
                }
            } else {
                move_to_trash(&resolved.target).map_err(map_fs_io_err)
            }
        })
        .await
        .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))??;

        ok_response()
    }
}
