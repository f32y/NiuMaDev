//! Multiplexed streaming file transfer handlers using non-zero streams (`StreamData`,
//! `StreamWindowUpdate`, `StreamClose`, `StreamControl`) with credit flow control and SHA-256.

use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui_tokio::run_blocking;
use nmd_base::id::WorkspaceId;
use nmd_platform::fs::open_regular_file_no_follow_allow_empty;
use nmd_remote_core::protocol::{
    RemoteBinaryTransferMeta, RemoteBlobPutResult, RemoteConnectionPath, RemoteError,
    RemoteErrorCode, RemoteFileTransferDirection, RemoteFileTransferOpenResult,
};
use nmd_remote_core::{
    DEFAULT_STREAM_WINDOW_BYTES, MAX_BINARY_TRANSFER_BYTES, RELAY_STREAM_WINDOW_BYTES,
    RELAY_STREAM_WINDOW_REFILL_THRESHOLD, STREAM_CLOSE_CANCELLED, STREAM_CLOSE_ERROR,
    STREAM_CLOSE_OK, STREAM_WINDOW_REFILL_THRESHOLD, StreamFlowController,
};
use nmd_storage::utils::sha256_hex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::fs::{File as TokioFile, remove_file as remove_file_async};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::warn;

use crate::host_service::RemoteHostService;
use crate::host_service::rpc::fs::resolve_workspace_path;
use crate::host_service::rpc::{RpcSessionState, to_json_value};
use crate::ws_channel::EncryptedChannel;

const STREAM_CHUNK_BYTES: usize = 32 * 1024;
const UPLOAD_QUEUE_CAP: usize = 64;

fn stream_window_for_path(path: RemoteConnectionPath) -> (u32, u32) {
    match path {
        RemoteConnectionPath::Relay | RemoteConnectionPath::Offline => (
            RELAY_STREAM_WINDOW_BYTES,
            RELAY_STREAM_WINDOW_REFILL_THRESHOLD,
        ),
        RemoteConnectionPath::Lan => (DEFAULT_STREAM_WINDOW_BYTES, STREAM_WINDOW_REFILL_THRESHOLD),
    }
}

static UPLOAD_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Host-side handle for an active multiplexed file download streaming to the client.
pub(super) struct ActiveDownloadStream {
    start_tx: Option<oneshot::Sender<()>>,
    credit_tx: mpsc::UnboundedSender<u32>,
    task: JoinHandle<()>,
}

impl ActiveDownloadStream {
    pub(super) fn trigger_start(&mut self) {
        if let Some(tx) = self.start_tx.take() {
            let _ = tx.send(());
        }
    }

    pub(super) fn grant_credit(&self, credit_bytes: u32) {
        let _ = self.credit_tx.send(credit_bytes);
    }

    pub(super) fn abort(self) {
        self.task.abort();
    }
}

pub(super) enum UploadStreamMsg {
    Data(Vec<u8>),
    Close { code: u16, reason: String },
}

/// Host-side handle for an active multiplexed file upload streaming from the client.
pub(super) struct ActiveUploadStream {
    tx: mpsc::Sender<UploadStreamMsg>,
    task: JoinHandle<()>,
}

impl ActiveUploadStream {
    pub(super) async fn send_data(&self, bytes: Vec<u8>) -> bool {
        self.tx.send(UploadStreamMsg::Data(bytes)).await.is_ok()
    }

    pub(super) async fn send_close(&self, code: u16, reason: String) {
        let _ = self.tx.send(UploadStreamMsg::Close { code, reason }).await;
    }

    pub(super) fn abort(self) {
        drop(self.tx);
        self.task.abort();
    }
}

pub(super) struct FileTransferOpenRequest {
    pub(super) workspace_id: WorkspaceId,
    pub(super) relative_path: String,
    pub(super) direction: RemoteFileTransferDirection,
    pub(super) byte_length: Option<u64>,
    pub(super) expected_sha256: Option<String>,
}

impl RemoteHostService {
    pub(super) async fn rpc_file_transfer_open(
        &self,
        channel: &EncryptedChannel,
        req: FileTransferOpenRequest,
        session: &mut RpcSessionState,
    ) -> Result<Value, RemoteError> {
        let root = self.resolve_workspace_root(&req.workspace_id).await?;

        match req.direction {
            RemoteFileTransferDirection::Download => {
                self.open_download_stream(channel, root, req.relative_path, session)
                    .await
            }
            RemoteFileTransferDirection::Upload => {
                self.open_upload_stream(
                    channel,
                    root,
                    req.relative_path,
                    req.byte_length,
                    req.expected_sha256,
                    session,
                )
                .await
            }
        }
    }

    async fn open_download_stream(
        &self,
        channel: &EncryptedChannel,
        root: PathBuf,
        relative_path: String,
        session: &mut RpcSessionState,
    ) -> Result<Value, RemoteError> {
        let (file, total_bytes, clean_rel) =
            run_blocking(move || -> Result<(fs::File, u64, String), RemoteError> {
                let resolved = resolve_workspace_path(&root, &relative_path, true)?;

                let (file, meta) = open_regular_file_no_follow_allow_empty(&resolved.target)
                    .map_err(|err| {
                        let code = if err.kind() == ErrorKind::PermissionDenied {
                            RemoteErrorCode::Forbidden
                        } else {
                            RemoteErrorCode::BadRequest
                        };

                        RemoteError::new(code, err.to_string())
                    })?;

                Ok((file, meta.len(), resolved.relative_path))
            })
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))??;

        let stream_id = session.allocate_stream_id();
        let (start_tx, start_rx) = oneshot::channel();
        let (credit_tx, mut credit_rx) = mpsc::unbounded_channel::<u32>();
        let ch = channel.clone();
        let (window_bytes, refill_threshold) = stream_window_for_path(session.path);

        let task = tokio::spawn(async move {
            // Wait until the client registers its receiver and signals start via StreamControl.
            if start_rx.await.is_err() {
                return;
            }

            let mut file = TokioFile::from_std(file);
            let mut flow = StreamFlowController::new(window_bytes, refill_threshold);
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; STREAM_CHUNK_BYTES];

            loop {
                let read_len = match file.read(&mut buf).await {
                    Ok(0) => {
                        let digest = hex::encode(hasher.finalize());
                        let _ = ch
                            .send_stream_close(stream_id, STREAM_CLOSE_OK, digest)
                            .await;
                        return;
                    }
                    Ok(n) => n,
                    Err(err) => {
                        let _ = ch
                            .send_stream_close(stream_id, STREAM_CLOSE_ERROR, err.to_string())
                            .await;
                        return;
                    }
                };

                let mut offset = 0usize;

                while offset < read_len {
                    let granted = flow.take_send_budget(read_len - offset);

                    if granted == 0 {
                        let Some(credit) = credit_rx.recv().await else {
                            return;
                        };

                        if flow.apply_remote_credit(credit).is_err() {
                            let _ = ch
                                .send_stream_close(
                                    stream_id,
                                    STREAM_CLOSE_ERROR,
                                    "invalid stream window update",
                                )
                                .await;

                            return;
                        }

                        continue;
                    }

                    let chunk = buf[offset..offset + granted].to_vec();
                    hasher.update(&chunk);

                    if ch.send_stream_data(stream_id, chunk).await.is_err() {
                        return;
                    }

                    offset += granted;
                }
            }
        });

        session.active_downloads.insert(
            stream_id,
            ActiveDownloadStream {
                start_tx: Some(start_tx),
                credit_tx,
                task,
            },
        );

        to_json_value(RemoteFileTransferOpenResult {
            stream_id,
            direction: RemoteFileTransferDirection::Download,
            relative_path: clean_rel,
            byte_length: total_bytes,
            sha256: None,
            window_bytes,
        })
    }

    async fn open_upload_stream(
        &self,
        channel: &EncryptedChannel,
        root: PathBuf,
        relative_path: String,
        byte_length: Option<u64>,
        expected_sha256: Option<String>,
        session: &mut RpcSessionState,
    ) -> Result<Value, RemoteError> {
        let (target_path, temp_path, clean_rel, std_file) = run_blocking(
            move || -> Result<(PathBuf, PathBuf, String, fs::File), RemoteError> {
                let resolved = resolve_workspace_path(&root, &relative_path, false)?;

                if resolved.relative_path.is_empty() {
                    return Err(RemoteError::new(
                        RemoteErrorCode::BadRequest,
                        "Upload path must not be workspace root",
                    ));
                }

                if let Some(parent) = resolved.target.parent()
                    && !parent.exists()
                {
                    fs::create_dir_all(parent).map_err(|err| {
                        RemoteError::new(RemoteErrorCode::Internal, err.to_string())
                    })?;
                }

                let counter = UPLOAD_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                let mut temp_name = resolved.target.as_os_str().to_os_string();
                temp_name.push(format!(".nmd-upload.{}.{counter}", process::id()));
                let temp_path = PathBuf::from(temp_name);

                let file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&temp_path)
                    .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

                Ok((resolved.target, temp_path, resolved.relative_path, file))
            },
        )
        .await
        .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))??;

        let stream_id = session.allocate_stream_id();
        let (tx, mut rx) = mpsc::channel::<UploadStreamMsg>(UPLOAD_QUEUE_CAP);
        let ch = channel.clone();
        let expected_hash_clone = expected_sha256.clone();
        let (window_bytes, refill_threshold) = stream_window_for_path(session.path);

        let task = tokio::spawn(async move {
            let mut file = Some(TokioFile::from_std(std_file));
            let mut flow = StreamFlowController::new(window_bytes, refill_threshold);
            let mut hasher = Sha256::new();
            let mut received: u64 = 0;

            while let Some(msg) = rx.recv().await {
                match msg {
                    UploadStreamMsg::Data(bytes) => {
                        let chunk_len = bytes.len() as u64;
                        received = received.saturating_add(chunk_len);

                        if let Some(limit) = byte_length
                            && received > limit
                        {
                            drop(file.take());
                            let _ = remove_file_async(&temp_path).await;

                            let _ = ch
                                .send_stream_close(
                                    stream_id,
                                    STREAM_CLOSE_ERROR,
                                    "upload exceeded declared byte length",
                                )
                                .await;

                            return;
                        }

                        if flow.record_received(bytes.len()).is_err() {
                            drop(file.take());
                            let _ = remove_file_async(&temp_path).await;

                            let _ = ch
                                .send_stream_close(
                                    stream_id,
                                    STREAM_CLOSE_ERROR,
                                    "upload exceeded stream credit window",
                                )
                                .await;

                            return;
                        }

                        hasher.update(&bytes);

                        if let Some(ref mut f) = file
                            && let Err(err) = f.write_all(&bytes).await
                        {
                            drop(file.take());
                            let _ = remove_file_async(&temp_path).await;
                            let _ = ch
                                .send_stream_close(stream_id, STREAM_CLOSE_ERROR, err.to_string())
                                .await;
                            return;
                        }

                        if let Some(refill) = flow.release_consumed(bytes.len())
                            && ch
                                .send_stream_window_update(stream_id, refill)
                                .await
                                .is_err()
                        {
                            drop(file.take());
                            let _ = remove_file_async(&temp_path).await;
                            return;
                        }
                    }
                    UploadStreamMsg::Close { code, reason } => {
                        if code != STREAM_CLOSE_OK {
                            drop(file.take());
                            let _ = remove_file_async(&temp_path).await;
                            return;
                        }

                        if let Some(ref mut f) = file
                            && let Err(err) = f.flush().await
                        {
                            drop(file.take());
                            let _ = remove_file_async(&temp_path).await;
                            let _ = ch
                                .send_stream_close(stream_id, STREAM_CLOSE_ERROR, err.to_string())
                                .await;
                            return;
                        }

                        drop(file.take());

                        if let Some(limit) = byte_length
                            && received != limit
                        {
                            let _ = remove_file_async(&temp_path).await;

                            let _ = ch
                                .send_stream_close(
                                    stream_id,
                                    STREAM_CLOSE_ERROR,
                                    "upload truncated before declared byte length",
                                )
                                .await;

                            return;
                        }

                        let actual_sha256 = hex::encode(hasher.finalize());

                        if let Some(expected) = expected_hash_clone.as_deref()
                            && !actual_sha256.eq_ignore_ascii_case(expected.trim())
                        {
                            let _ = remove_file_async(&temp_path).await;

                            let _ = ch
                                .send_stream_close(
                                    stream_id,
                                    STREAM_CLOSE_ERROR,
                                    "upload SHA-256 mismatch",
                                )
                                .await;

                            return;
                        }

                        let client_digest = reason.trim();

                        if !client_digest.is_empty()
                            && !actual_sha256.eq_ignore_ascii_case(client_digest)
                        {
                            let _ = remove_file_async(&temp_path).await;

                            let _ = ch
                                .send_stream_close(
                                    stream_id,
                                    STREAM_CLOSE_ERROR,
                                    "upload close SHA-256 mismatch",
                                )
                                .await;

                            return;
                        }

                        let temp_move = temp_path.clone();
                        let target_move = target_path.clone();

                        let commit_res = run_blocking(move || {
                            if let Err(err) = fs::rename(&temp_move, &target_move) {
                                let _ = fs::remove_file(&target_move);
                                fs::rename(&temp_move, &target_move).map_err(|_| err)
                            } else {
                                Ok(())
                            }
                        })
                        .await;

                        match commit_res {
                            Ok(Ok(())) => {
                                let _ = ch
                                    .send_stream_close(stream_id, STREAM_CLOSE_OK, actual_sha256)
                                    .await;
                            }
                            Ok(Err(err)) => {
                                let _ = remove_file_async(&temp_path).await;

                                let _ = ch
                                    .send_stream_close(
                                        stream_id,
                                        STREAM_CLOSE_ERROR,
                                        err.to_string(),
                                    )
                                    .await;
                            }
                            Err(err) => {
                                let _ = remove_file_async(&temp_path).await;

                                let _ = ch
                                    .send_stream_close(
                                        stream_id,
                                        STREAM_CLOSE_ERROR,
                                        err.to_string(),
                                    )
                                    .await;
                            }
                        }

                        return;
                    }
                }
            }

            // Channel closed without STREAM_CLOSE_OK (client disconnected mid-upload).
            drop(file.take());
            warn!(
                stream = stream_id,
                "cleaning up incomplete remote file upload"
            );
            let _ = remove_file_async(&temp_path).await;
        });

        session
            .active_uploads
            .insert(stream_id, ActiveUploadStream { tx, task });

        to_json_value(RemoteFileTransferOpenResult {
            stream_id,
            direction: RemoteFileTransferDirection::Upload,
            relative_path: clean_rel,
            byte_length: byte_length.unwrap_or(0),
            sha256: expected_sha256,
            window_bytes,
        })
    }

    /// Streams an in-memory binary payload (blob or HTML render) to the client over a non-zero
    /// multiplexed bulk stream with credit flow control and zero extra start-RTT.
    pub(super) fn open_memory_download_stream(
        &self,
        channel: &EncryptedChannel,
        media_type: String,
        title: Option<String>,
        bytes: Vec<u8>,
        session: &mut RpcSessionState,
    ) -> Result<Value, RemoteError> {
        if bytes.len() > MAX_BINARY_TRANSFER_BYTES {
            return Err(RemoteError::new(
                RemoteErrorCode::PayloadTooLarge,
                "Binary payload exceeds transfer limit",
            ));
        }

        let byte_length = bytes.len() as u64;
        let stream_id = session.allocate_stream_id();
        let (credit_tx, mut credit_rx) = mpsc::unbounded_channel::<u32>();
        let ch = channel.clone();
        let (window_bytes, refill_threshold) = stream_window_for_path(session.path);

        let task = tokio::spawn(async move {
            let mut flow = StreamFlowController::new(window_bytes, refill_threshold);
            let mut offset = 0usize;

            while offset < bytes.len() {
                let remaining = bytes.len() - offset;
                let desired = remaining.min(STREAM_CHUNK_BYTES);
                let granted = flow.take_send_budget(desired);

                if granted == 0 {
                    let Some(credit) = credit_rx.recv().await else {
                        return;
                    };

                    if flow.apply_remote_credit(credit).is_err() {
                        let _ = ch
                            .send_stream_close(
                                stream_id,
                                STREAM_CLOSE_ERROR,
                                "invalid stream window update",
                            )
                            .await;

                        return;
                    }

                    continue;
                }

                let chunk = bytes[offset..offset + granted].to_vec();

                if ch.send_stream_data(stream_id, chunk).await.is_err() {
                    return;
                }

                offset += granted;
            }

            let _ = ch.send_stream_close(stream_id, STREAM_CLOSE_OK, "").await;
        });

        session.active_downloads.insert(
            stream_id,
            ActiveDownloadStream {
                start_tx: None,
                credit_tx,
                task,
            },
        );

        to_json_value(RemoteBinaryTransferMeta {
            stream_id,
            media_type,
            byte_length,
            title,
            window_bytes,
        })
    }

    /// Opens a flow-controlled multiplexed upload stream for a content-addressed chat blob.
    pub(super) fn open_blob_upload_stream(
        &self,
        channel: &EncryptedChannel,
        media_type: String,
        byte_length: u64,
        expected_sha256: String,
        session: &mut RpcSessionState,
    ) -> Result<Value, RemoteError> {
        if byte_length > MAX_BINARY_TRANSFER_BYTES as u64 {
            return Err(RemoteError::new(
                RemoteErrorCode::PayloadTooLarge,
                "Blob exceeds 16 MiB transfer limit",
            ));
        }

        let stream_id = session.allocate_stream_id();
        let (tx, mut rx) = mpsc::channel::<UploadStreamMsg>(UPLOAD_QUEUE_CAP);
        let ch = channel.clone();
        let blobs = Arc::clone(self.inner.runtime.blobs());
        let (window_bytes, refill_threshold) = stream_window_for_path(session.path);

        let task = tokio::spawn(async move {
            let mut flow = StreamFlowController::new(window_bytes, refill_threshold);
            let mut buf = Vec::with_capacity((byte_length as usize).min(256 * 1024));

            while let Some(msg) = rx.recv().await {
                match msg {
                    UploadStreamMsg::Data(chunk) => {
                        let next_len = buf.len().saturating_add(chunk.len());

                        if next_len as u64 > byte_length {
                            let _ = ch
                                .send_stream_close(
                                    stream_id,
                                    STREAM_CLOSE_ERROR,
                                    "blob upload exceeded declared byte length",
                                )
                                .await;

                            return;
                        }

                        if flow.record_received(chunk.len()).is_err() {
                            let _ = ch
                                .send_stream_close(
                                    stream_id,
                                    STREAM_CLOSE_ERROR,
                                    "blob upload exceeded stream credit window",
                                )
                                .await;

                            return;
                        }

                        buf.extend_from_slice(&chunk);

                        if let Some(refill) = flow.release_consumed(chunk.len())
                            && ch
                                .send_stream_window_update(stream_id, refill)
                                .await
                                .is_err()
                        {
                            return;
                        }
                    }
                    UploadStreamMsg::Close { code, .. } => {
                        if code != STREAM_CLOSE_OK {
                            return;
                        }

                        if buf.len() as u64 != byte_length {
                            let _ = ch
                                .send_stream_close(
                                    stream_id,
                                    STREAM_CLOSE_ERROR,
                                    "blob upload truncated before declared byte length",
                                )
                                .await;

                            return;
                        }

                        let expected = expected_sha256.clone();
                        let media = media_type.clone();
                        let blobs_store = Arc::clone(&blobs);

                        let stored = run_blocking(move || {
                            let digest = sha256_hex(&buf);

                            if !digest.eq_ignore_ascii_case(expected.trim()) {
                                return Err("blob SHA-256 mismatch".to_string());
                            }

                            blobs_store
                                .put(&buf, &media)
                                .map(|_| digest)
                                .map_err(|err| err.to_string())
                        })
                        .await;

                        match stored {
                            Ok(Ok(digest)) => {
                                let _ = ch
                                    .send_stream_close(stream_id, STREAM_CLOSE_OK, digest)
                                    .await;
                            }
                            Ok(Err(reason)) => {
                                warn!(reason = %reason, "discarded or failed storing uploaded blob");
                                let _ = ch
                                    .send_stream_close(stream_id, STREAM_CLOSE_ERROR, reason)
                                    .await;
                            }
                            Err(err) => {
                                warn!(error = %err, "blob upload worker panicked");

                                let _ = ch
                                    .send_stream_close(
                                        stream_id,
                                        STREAM_CLOSE_ERROR,
                                        err.to_string(),
                                    )
                                    .await;
                            }
                        }

                        return;
                    }
                }
            }
        });

        session
            .active_uploads
            .insert(stream_id, ActiveUploadStream { tx, task });

        to_json_value(RemoteBlobPutResult::UploadReady {
            stream_id,
            window_bytes,
        })
    }

    pub(crate) async fn handle_stream_data(
        &self,
        channel: &EncryptedChannel,
        stream: u32,
        bytes: Vec<u8>,
        session: &mut RpcSessionState,
    ) {
        if let Some(upload) = session.active_uploads.get(&stream) {
            if !upload.send_data(bytes).await {
                session.active_uploads.remove(&stream);
            }
            return;
        }

        let _ = channel
            .send_stream_close(stream, STREAM_CLOSE_ERROR, "stream not bound")
            .await;
    }

    pub(crate) async fn handle_stream_control(
        &self,
        channel: &EncryptedChannel,
        stream: u32,
        bytes: Vec<u8>,
        session: &mut RpcSessionState,
    ) {
        if let Some(download) = session.active_downloads.get_mut(&stream) {
            if bytes == b"start" {
                download.trigger_start();
                return;
            }

            if bytes == b"cancel" {
                if let Some(dl) = session.active_downloads.remove(&stream) {
                    dl.abort();
                }

                let _ = channel
                    .send_stream_close(stream, STREAM_CLOSE_CANCELLED, "cancelled")
                    .await;

                return;
            }
        }

        let _ = channel
            .send_stream_close(stream, STREAM_CLOSE_ERROR, "stream control unsupported")
            .await;
    }

    pub(crate) fn handle_stream_window_update(
        &self,
        stream: u32,
        credit_bytes: u32,
        session: &mut RpcSessionState,
    ) {
        if let Some(download) = session.active_downloads.get(&stream) {
            download.grant_credit(credit_bytes);
        }
    }

    pub(crate) async fn handle_stream_close(
        &self,
        stream: u32,
        code: u16,
        reason: String,
        session: &mut RpcSessionState,
    ) {
        if let Some(download) = session.active_downloads.remove(&stream) {
            download.abort();
        }

        if let Some(upload) = session.active_uploads.remove(&stream) {
            upload.send_close(code, reason).await;
            // Let the writer task finish flushing, verifying SHA-256, renaming, and replying.
            drop(upload.task);
        }
    }
}
