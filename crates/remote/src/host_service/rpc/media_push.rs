//! Streamed binary blob transfer, HTML render retrieval, and push notification registration RPC helpers.

use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use gpui_tokio::run_blocking;
use nmd_base::id::{BlobId, DeviceId, HtmlRenderId};
use nmd_base::url::is_loopback_host;
use nmd_html_render::inject_csp_meta_into_html;
use nmd_protocol::chat::BlobRef;
use nmd_remote_core::protocol::{
    RemoteBlobPutResult, RemoteError, RemoteErrorCode, RemotePushRegistration,
};
use nmd_storage::records::RemoteDevicePushUpdate;
use serde_json::Value;
use url::Url;

use crate::host_service::RemoteHostService;
use crate::host_service::rpc::{RpcSessionState, ok_response, to_json_value};
use crate::push_sender::push_key_aad;
use crate::ws_channel::EncryptedChannel;

impl RemoteHostService {
    pub(super) async fn rpc_blob_put_init(
        &self,
        channel: &EncryptedChannel,
        media_type: String,
        byte_length: u64,
        sha256: String,
        session: &mut RpcSessionState,
    ) -> Result<Value, RemoteError> {
        let blob_id = BlobId::from(sha256.clone());
        let blobs = Arc::clone(self.inner.runtime.blobs());
        let check_id = blob_id.clone();

        let already_present = run_blocking(move || blobs.has(&check_id))
            .await
            .map_err(|err| {
                RemoteError::new(
                    RemoteErrorCode::Internal,
                    format!("Blob lookup failed: {err}"),
                )
            })?;

        if already_present {
            return to_json_value(RemoteBlobPutResult::AlreadyPresent {
                blob: BlobRef {
                    blob_id,
                    media_type,
                    byte_length,
                },
            });
        }

        self.open_blob_upload_stream(channel, media_type, byte_length, sha256, session)
    }

    pub(super) async fn rpc_blob_get(
        &self,
        channel: &EncryptedChannel,
        blob_id: BlobId,
        session: &mut RpcSessionState,
    ) -> Result<Value, RemoteError> {
        let blobs = Arc::clone(self.inner.runtime.blobs());

        let stored = run_blocking(move || blobs.get(&blob_id))
            .await
            .map_err(|err| {
                RemoteError::new(
                    RemoteErrorCode::Internal,
                    format!("Blob read failed: {err}"),
                )
            })?
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Blob not found"))?;

        self.open_memory_download_stream(
            channel,
            stored.reference.media_type,
            None,
            stored.bytes,
            session,
        )
    }

    pub(super) async fn rpc_html_render_get(
        &self,
        channel: &EncryptedChannel,
        render_id: HtmlRenderId,
        session: &mut RpcSessionState,
    ) -> Result<Value, RemoteError> {
        let renders = Arc::clone(self.inner.runtime.html_renders());

        let stored = run_blocking(move || renders.get(&render_id))
            .await
            .map_err(|err| {
                RemoteError::new(
                    RemoteErrorCode::Internal,
                    format!("HTML render read failed: {err}"),
                )
            })?
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "HTML render not found"))?;

        let secured_html = inject_csp_meta_into_html(&stored.html);

        self.open_memory_download_stream(
            channel,
            "text/html; charset=utf-8".to_string(),
            None,
            secured_html.into_bytes(),
            session,
        )
    }

    pub(super) async fn rpc_push_register(
        &self,
        device_id: &DeviceId,
        registration: RemotePushRegistration,
    ) -> Result<Value, RemoteError> {
        let rt = &self.inner.runtime;
        let endpoint = registration.endpoint.trim().to_string();
        let parsed_endpoint = Url::parse(&endpoint).map_err(|_| {
            RemoteError::new(RemoteErrorCode::BadRequest, "Invalid push endpoint URL")
        })?;

        let is_loopback_http = parsed_endpoint.scheme() == "http"
            && parsed_endpoint.host_str().is_some_and(is_loopback_host);

        if parsed_endpoint.scheme() != "https" && !is_loopback_http {
            return Err(RemoteError::new(
                RemoteErrorCode::BadRequest,
                "Push endpoint must use HTTPS",
            ));
        }

        let raw_key = STANDARD
            .decode(registration.key_base64.trim())
            .map_err(|_| RemoteError::new(RemoteErrorCode::BadRequest, "Invalid push key"))?;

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

    pub(super) async fn rpc_push_unregister(
        &self,
        device_id: &DeviceId,
    ) -> Result<Value, RemoteError> {
        let push_update = RemoteDevicePushUpdate {
            device_id: device_id.clone(),
            push_endpoint: None,
            push_token: None,
            push_environment: None,
            push_key_enc: None,
            push_types: Vec::new(),
        };

        self.inner
            .runtime
            .db()
            .write(move |db| db.update_remote_paired_device_push(&push_update))
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

        ok_response()
    }
}
