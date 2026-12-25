//! Binary blob transfer, HTML render retrieval, and push notification registration RPC handlers.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use gpui_tokio::run_blocking;
use nmd_base::id::{BlobId, DeviceId};
use nmd_protocol::chat::BlobRef;
use nmd_remote_core::protocol::{RemoteBlobPutResult, RemoteCommand, RemoteError, RemoteErrorCode};
use nmd_storage::records::RemoteDevicePushUpdate;
use nmd_storage::utils::sha256_hex;
use serde_json::Value;
use tracing::warn;
use url::Url;

use super::{RpcSessionState, ok_response, to_json_value};
use crate::host_service::{PendingBlobUpload, RemoteHostService};
use crate::push_sender::push_key_aad;
use crate::ws_channel::EncryptedChannel;

impl RemoteHostService {
    pub(super) async fn dispatch_media_push_rpc(
        &self,
        device_id: &DeviceId,
        channel: &EncryptedChannel,
        command: RemoteCommand,
        session: &mut RpcSessionState,
    ) -> Result<Value, RemoteError> {
        let rt = &self.inner.runtime;

        match command {
            RemoteCommand::BlobPutInit {
                media_type,
                byte_length,
                sha256,
            } => {
                let blob_id = BlobId::from(sha256.clone());
                let blobs = Arc::clone(rt.blobs());
                let check_id = blob_id.clone();

                let already_present =
                    run_blocking(move || blobs.has(&check_id))
                        .await
                        .map_err(|err| {
                            RemoteError::new(
                                RemoteErrorCode::Internal,
                                format!("Blob lookup failed: {err}"),
                            )
                        })?;

                if already_present {
                    let result = RemoteBlobPutResult::AlreadyPresent {
                        blob: BlobRef {
                            blob_id,
                            media_type,
                            byte_length,
                        },
                    };

                    return to_json_value(result);
                }

                let transfer_id = self.inner.next_transfer_id.fetch_add(1, Ordering::Relaxed);

                session.pending_uploads.insert(
                    transfer_id,
                    PendingBlobUpload {
                        media_type,
                        byte_length,
                        sha256,
                    },
                );

                to_json_value(RemoteBlobPutResult::UploadReady { transfer_id })
            }
            RemoteCommand::BlobGet { blob_id } => {
                let blobs = Arc::clone(rt.blobs());

                let stored = run_blocking(move || blobs.get(&blob_id))
                    .await
                    .map_err(|err| {
                        RemoteError::new(
                            RemoteErrorCode::Internal,
                            format!("Blob read failed: {err}"),
                        )
                    })?
                    .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Blob not found"))?;

                self.spawn_binary_download(channel, stored.reference.media_type, stored.bytes)
            }
            RemoteCommand::HtmlRenderGet { render_id } => {
                let renders = Arc::clone(rt.html_renders());

                let stored = run_blocking(move || renders.get(&render_id))
                    .await
                    .map_err(|err| {
                        RemoteError::new(
                            RemoteErrorCode::Internal,
                            format!("HTML render read failed: {err}"),
                        )
                    })?
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::NotFound, "HTML render not found")
                    })?;

                self.spawn_binary_download(
                    channel,
                    "text/html; charset=utf-8".to_string(),
                    stored.html.into_bytes(),
                )
            }
            RemoteCommand::PushRegister { registration } => {
                let endpoint = registration.endpoint.trim().to_string();
                let parsed_endpoint = Url::parse(&endpoint).map_err(|_| {
                    RemoteError::new(RemoteErrorCode::BadRequest, "Invalid push endpoint URL")
                })?;

                let is_loopback_http = parsed_endpoint.scheme() == "http"
                    && matches!(
                        parsed_endpoint.host_str(),
                        Some("127.0.0.1" | "localhost" | "[::1]")
                    );

                if parsed_endpoint.scheme() != "https" && !is_loopback_http {
                    return Err(RemoteError::new(
                        RemoteErrorCode::BadRequest,
                        "Push endpoint must use HTTPS",
                    ));
                }

                let raw_key = STANDARD
                    .decode(registration.key_base64.trim())
                    .map_err(|_| {
                        RemoteError::new(RemoteErrorCode::BadRequest, "Invalid push key")
                    })?;

                if raw_key.len() != 32 {
                    return Err(RemoteError::new(
                        RemoteErrorCode::BadRequest,
                        "Push key must be 32 bytes",
                    ));
                }

                let aad = push_key_aad(device_id);
                let enc_key = rt
                    .cipher()
                    .encrypt_bytes_with_aad(&raw_key, aad.as_bytes())
                    .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

                let push_update = RemoteDevicePushUpdate {
                    device_id: device_id.clone(),
                    push_endpoint: Some(endpoint),
                    push_token: Some(registration.token),
                    push_environment: Some(registration.environment),
                    push_key_enc: Some(enc_key),
                    push_types: registration.push_types,
                };

                rt.db()
                    .write(move |db| db.update_remote_paired_device_push(&push_update))
                    .await
                    .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

                ok_response()
            }
            RemoteCommand::PushUnregister => {
                let push_update = RemoteDevicePushUpdate {
                    device_id: device_id.clone(),
                    push_endpoint: None,
                    push_token: None,
                    push_environment: None,
                    push_key_enc: None,
                    push_types: Vec::new(),
                };

                rt.db()
                    .write(move |db| db.update_remote_paired_device_push(&push_update))
                    .await
                    .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

                ok_response()
            }
            _ => unreachable!("non-media/push command routed to dispatch_media_push_rpc"),
        }
    }

    pub(crate) async fn finish_blob_upload(&self, meta: PendingBlobUpload, bytes: Vec<u8>) {
        if bytes.len() as u64 != meta.byte_length {
            warn!("discarded blob upload: byte length mismatch");
            return;
        }

        let blobs = Arc::clone(self.inner.runtime.blobs());

        let result = run_blocking(move || {
            let digest = sha256_hex(&bytes);

            if digest != meta.sha256 {
                return Err("sha256 mismatch".to_string());
            }

            blobs
                .put(&bytes, &meta.media_type)
                .map(|_| ())
                .map_err(|err| err.to_string())
        })
        .await;

        match result {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => {
                warn!(reason = %reason, "discarded or failed storing uploaded blob");
            }
            Err(err) => {
                warn!(error = %err, "blob upload worker panicked");
            }
        }
    }
}
