//! WebAssembly bridge exposing NiuMaDev v3 Noise cryptography, framing, pairing,
//! chat replica state projection, and diff computation to the Cloudflare Pages SPA.

use std::collections::HashMap;
use std::fmt::Write as _;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use js_sys::{Array, Object, Reflect, Uint8Array};
use nmd_base::id::{ChatId, DeviceId, SubagentId};
use nmd_base::url::sanitize_external_http_url;
use nmd_chat_core::is_inline_sigil_boundary;
use nmd_chat_core::question_form::{OTHER_OPTION_SENTINEL, QuestionFormState};
use nmd_html_render::{HTML_RENDER_DOCUMENT_CSP, inject_csp_meta_into_html};
use nmd_protocol::brand_catalog::resolve_icon_key;
use nmd_protocol::chat::{
    ChatDelta, ChatSnapshot, QuestionField, is_client_mcp_approval_option_id,
};
use nmd_remote_core::protocol::{
    RemoteClientHello, RemoteFeedEntry, RemoteHostHello, RemotePushEnvironment, RemotePushPayload,
    RemotePushType, RemoteRelayHint,
};
use nmd_remote_core::sync::{
    BackgroundTaskSyncEngine, BackgroundTaskSyncInput, CatalogSyncInput, ChatSyncEngine,
    ChatSyncInput, ConnectionRetryPolicy, DialFailureKind, HostCatalogSyncEngine,
    SubagentSyncEngine, SubagentSyncInput, SyncPageConfig, ordered_relay_urls,
};
use nmd_remote_core::{
    ChatViewReplica, ClientHandshakeMachine, DecodedTransportPacket, DeltaApplyOutcome, DeviceKey,
    DialErrorKind, EncryptedFrameCodec, FrameType, PagePrependRequest, PairedHostEndpoints,
    PairingUri, PrependOutcome, PushRegistrationPlanInput, StreamClosePayload, TranscriptStreamKey,
    TransportConstants, allocate_monotonic_hello_ms, classify_ws_close, compute_diff_payload_json,
    compute_push_registration_fingerprint, decode_public_key_b64, dial_error_priority,
    encode_public_key_b64, encode_stream_window_update, format_grouped_device_id,
    merge_host_hello_endpoints, open_push_payload, render_chat_payload_json, seal_push_payload,
};
use serde::de::value::{Error as DeValueError, StrDeserializer};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wasm_bindgen::prelude::*;
use zeroize::Zeroizing;

fn js_err(message: impl ToString) -> JsValue {
    JsValue::from_str(&message.to_string())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PairingUriDto {
    host_id: String,
    host_public_key_b64: String,
    psk_b64: String,
    host_name: String,
    lan_addresses: Vec<String>,
    lan_wt_cert_hashes: Vec<String>,
    lan_wss_urls: Vec<String>,
    relay: Option<RemoteRelayHint>,
}

/// Static X25519 device identity persisted in browser IndexedDB (wrapped by a WebCrypto KEK).
#[wasm_bindgen]
pub struct WasmDeviceKey {
    inner: DeviceKey,
}

#[wasm_bindgen]
impl WasmDeviceKey {
    #[wasm_bindgen]
    pub fn generate() -> Result<Self, JsValue> {
        let inner = DeviceKey::generate().map_err(js_err)?;
        Ok(Self { inner })
    }

    #[wasm_bindgen(js_name = fromCombinedBytes)]
    pub fn from_combined_bytes(bytes: &[u8]) -> Result<Self, JsValue> {
        let inner = DeviceKey::from_combined_bytes(bytes).map_err(js_err)?;
        Ok(Self { inner })
    }

    #[wasm_bindgen(js_name = toCombinedBytes)]
    pub fn to_combined_bytes(&self) -> Vec<u8> {
        self.inner.to_combined_bytes().to_vec()
    }

    #[wasm_bindgen(js_name = deviceId)]
    pub fn device_id(&self) -> String {
        self.inner.device_id().as_str().to_string()
    }

    #[wasm_bindgen(js_name = formattedDeviceId)]
    pub fn formatted_device_id(&self) -> String {
        format_grouped_device_id(self.inner.device_id().as_str())
    }

    #[wasm_bindgen(js_name = publicKeyB64)]
    pub fn public_key_b64(&self) -> String {
        self.inner.public_key_b64()
    }
}

/// Parses either a `nmd://pair?v=3&...` URI or a `https://nmd.f32.io/#pair=...` link into JSON.
#[wasm_bindgen(js_name = parsePairingUri)]
pub fn parse_pairing_uri(raw: &str) -> Result<String, JsValue> {
    parse_pairing_uri_inner(raw).map_err(js_err)
}

fn parse_pairing_uri_inner(raw: &str) -> Result<String, String> {
    let parsed = PairingUri::parse(raw).map_err(|err| err.to_string())?;

    let dto = PairingUriDto {
        host_id: parsed.host_id.as_str().to_string(),
        host_public_key_b64: encode_public_key_b64(&parsed.host_public_key),
        psk_b64: STANDARD.encode(parsed.psk),
        host_name: parsed.host_name.clone(),
        lan_addresses: parsed.lan_addresses.clone(),
        lan_wt_cert_hashes: parsed.lan_wt_cert_hashes.clone(),
        lan_wss_urls: parsed.lan_wss_urls.clone(),
        relay: parsed.relay.clone(),
    };

    serde_json::to_string(&dto).map_err(|err| err.to_string())
}

#[wasm_bindgen(js_name = formatDeviceId)]
pub fn format_device_id(raw: &str) -> String {
    format_grouped_device_id(raw)
}

#[wasm_bindgen(js_name = sha256Hex)]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Decodes a Base64URL-encoded 32-byte SHA-256 WebTransport certificate hash to raw bytes.
#[wasm_bindgen(js_name = decodeBase64Url32)]
pub fn decode_base64url_32(encoded: &str) -> Result<Vec<u8>, JsValue> {
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded.trim())
        .map_err(|_| js_err("invalid base64url certificate hash"))?;

    if bytes.len() != 32 {
        return Err(js_err("certificate hash must be 32 bytes"));
    }

    Ok(bytes)
}

/// Computes line-level diff and unified patch JSON from a `ToolDiff` JSON payload.
#[wasm_bindgen(js_name = computeToolDiffJson)]
pub fn compute_tool_diff_json(diff_json: &str) -> Result<String, JsValue> {
    compute_diff_payload_json(diff_json).map_err(js_err)
}

/// Decrypts a sealed v3 ChaCha20-Poly1305 push notification payload into JSON.
#[wasm_bindgen(js_name = openSealedPushJson)]
pub fn open_sealed_push_json(
    sealed_b64: &str,
    key_b64: &str,
    host_id: &str,
) -> Result<String, JsValue> {
    open_sealed_push_inner(sealed_b64, key_b64, host_id).map_err(js_err)
}

/// Alias of `openSealedPushJson` for browser push payload decryption.
#[wasm_bindgen(js_name = decryptPushPayloadJson)]
pub fn decrypt_push_payload_json(
    sealed_b64: &str,
    key_b64: &str,
    host_id: &str,
) -> Result<String, JsValue> {
    open_sealed_push_inner(sealed_b64, key_b64, host_id).map_err(js_err)
}

/// Encrypts a `RemotePushPayload` JSON object with ChaCha20-Poly1305 using `payload.host` as AAD.
#[wasm_bindgen(js_name = sealPushPayloadJson)]
pub fn seal_push_payload_json(payload_json: &str, key_b64: &str) -> Result<String, JsValue> {
    seal_push_payload_inner(payload_json, key_b64).map_err(js_err)
}

fn decode_push_key(key_b64: &str) -> Result<[u8; 32], String> {
    let key_vec = STANDARD
        .decode(key_b64.trim())
        .map_err(|_| "invalid base64 push key".to_string())?;
    key_vec
        .try_into()
        .map_err(|_| "push key must be 32 bytes".to_string())
}

fn open_sealed_push_inner(
    sealed_b64: &str,
    key_b64: &str,
    host_id: &str,
) -> Result<String, String> {
    let key = decode_push_key(key_b64)?;
    let payload = open_push_payload(&key, &DeviceId::from(host_id), sealed_b64)
        .map_err(|err| err.to_string())?;
    serde_json::to_string(&payload).map_err(|err| err.to_string())
}

fn seal_push_payload_inner(payload_json: &str, key_b64: &str) -> Result<String, String> {
    let key = decode_push_key(key_b64)?;
    let payload: RemotePushPayload = serde_json::from_str(payload_json)
        .map_err(|err| format!("invalid RemotePushPayload JSON: {err}"))?;
    seal_push_payload(&key, &payload).map_err(|err| err.to_string())
}

/// Validates and normalizes an external `http://` or `https://` URL, returning `None` when blocked.
#[wasm_bindgen(js_name = sanitizeExternalHttpUrl)]
pub fn sanitize_external_http_url_wasm(raw: &str) -> Option<String> {
    sanitize_external_http_url(raw)
}

/// Returns the HTTP response CSP string enforced on sandboxed HTML render documents.
#[wasm_bindgen(js_name = htmlRenderDocumentCsp)]
pub fn html_render_document_csp() -> String {
    HTML_RENDER_DOCUMENT_CSP.to_string()
}

/// Ensures an HTML render document contains the canonical sandbox CSP `<meta>` tag in `<head>`.
#[wasm_bindgen(js_name = wrapHtmlRenderDocument)]
pub fn wrap_html_render_document(html: &str) -> String {
    inject_csp_meta_into_html(html)
}

/// Returns the sentinel option ID representing the free-form "Other" choice in question forms.
#[wasm_bindgen(js_name = questionOtherOptionSentinel)]
pub fn question_other_option_sentinel() -> String {
    OTHER_OPTION_SENTINEL.to_string()
}

/// Seeds initial `QuestionFormState` JSON from a `QuestionField[]` JSON array.
#[wasm_bindgen(js_name = questionFormDefaultsJson)]
pub fn question_form_defaults_json(questions_json: &str) -> Result<String, JsValue> {
    question_form_defaults_inner(questions_json).map_err(js_err)
}

/// Validates a `QuestionFormState` JSON object against a `QuestionField[]` JSON array.
#[wasm_bindgen(js_name = validateQuestionAnswersJson)]
pub fn validate_question_answers_json(
    questions_json: &str,
    form_state_json: &str,
) -> Result<String, JsValue> {
    validate_question_answers_inner(questions_json, form_state_json).map_err(js_err)
}

/// Serializes a `QuestionFormState` JSON object into the host answer map JSON.
#[wasm_bindgen(js_name = buildQuestionAnswersJson)]
pub fn build_question_answers_json(
    questions_json: &str,
    form_state_json: &str,
) -> Result<String, JsValue> {
    build_question_answers_inner(questions_json, form_state_json).map_err(js_err)
}

/// Returns `true` when `option_id` is a client-managed MCP server approval option.
#[wasm_bindgen(js_name = isClientMcpApprovalOptionId)]
pub fn is_client_mcp_approval_option_id_wasm(option_id: &str) -> bool {
    is_client_mcp_approval_option_id(option_id)
}

fn question_form_defaults_inner(questions_json: &str) -> Result<String, String> {
    let fields: Vec<QuestionField> = serde_json::from_str(questions_json)
        .map_err(|err| format!("invalid QuestionField[] JSON: {err}"))?;
    let state = QuestionFormState::from_fields(&fields);
    serde_json::to_string(&state).map_err(|err| err.to_string())
}

fn validate_question_answers_inner(
    questions_json: &str,
    form_state_json: &str,
) -> Result<String, String> {
    let fields: Vec<QuestionField> = serde_json::from_str(questions_json)
        .map_err(|err| format!("invalid QuestionField[] JSON: {err}"))?;
    let state: QuestionFormState = serde_json::from_str(form_state_json)
        .map_err(|err| format!("invalid QuestionFormState JSON: {err}"))?;
    let report = state.validate(&fields);
    serde_json::to_string(&report).map_err(|err| err.to_string())
}

fn build_question_answers_inner(
    questions_json: &str,
    form_state_json: &str,
) -> Result<String, String> {
    let fields: Vec<QuestionField> = serde_json::from_str(questions_json)
        .map_err(|err| format!("invalid QuestionField[] JSON: {err}"))?;
    let state: QuestionFormState = serde_json::from_str(form_state_json)
        .map_err(|err| format!("invalid QuestionFormState JSON: {err}"))?;
    let answers = state.build_answers(&fields);
    serde_json::to_string(&answers).map_err(|err| err.to_string())
}

fn new_client_handshake(
    local_key: DeviceKey,
    host_pub_b64: &str,
    psk_b64: Option<&str>,
) -> Result<ClientHandshakeMachine, String> {
    let host_public_key = decode_public_key_b64(host_pub_b64).map_err(|err| err.to_string())?;

    let psk = match psk_b64 {
        Some(raw) => {
            let decoded = Zeroizing::new(
                STANDARD
                    .decode(raw.trim())
                    .map_err(|_| "invalid base64 PSK".to_string())?,
            );

            let arr: [u8; 32] = decoded
                .as_slice()
                .try_into()
                .map_err(|_| "PSK must be 32 bytes".to_string())?;

            Some(arr)
        }
        None => None,
    };

    Ok(ClientHandshakeMachine::new(local_key, host_public_key, psk))
}

/// Drives the client side of the v4 1-RTT Noise IK / IKpsk1 handshake (7-byte preface prepended to msg1).
#[wasm_bindgen]
pub struct WasmHandshake {
    machine: ClientHandshakeMachine,
}

#[wasm_bindgen]
impl WasmHandshake {
    #[wasm_bindgen(js_name = newChannel)]
    pub fn new_channel(device_key: &WasmDeviceKey, host_pub_b64: &str) -> Result<Self, JsValue> {
        let machine =
            new_client_handshake(device_key.inner.clone(), host_pub_b64, None).map_err(js_err)?;
        Ok(Self { machine })
    }

    #[wasm_bindgen(js_name = newPairing)]
    pub fn new_pairing(
        device_key: &WasmDeviceKey,
        host_pub_b64: &str,
        psk_b64: &str,
    ) -> Result<Self, JsValue> {
        let machine = new_client_handshake(device_key.inner.clone(), host_pub_b64, Some(psk_b64))
            .map_err(js_err)?;
        Ok(Self { machine })
    }

    #[wasm_bindgen(js_name = buildInitPacket)]
    pub fn build_init_packet(&mut self, client_hello_json: &str) -> Result<Vec<u8>, JsValue> {
        let hello: RemoteClientHello = serde_json::from_str(client_hello_json)
            .map_err(|err| js_err(format!("invalid RemoteClientHello JSON: {err}")))?;

        self.machine.build_init_packet(&hello).map_err(js_err)
    }

    #[wasm_bindgen]
    pub fn finish(&mut self, msg2_bytes: &[u8]) -> Result<WasmHandshakeResult, JsValue> {
        let (host_hello, transport) = self.machine.finish(msg2_bytes).map_err(js_err)?;
        let host_hello_json = serde_json::to_string(&host_hello).map_err(js_err)?;

        Ok(WasmHandshakeResult {
            host_hello_json,
            transport: Some(WasmTransport {
                codec: EncryptedFrameCodec::new(transport),
            }),
        })
    }
}

#[wasm_bindgen]
pub struct WasmHandshakeResult {
    host_hello_json: String,
    transport: Option<WasmTransport>,
}

#[wasm_bindgen]
impl WasmHandshakeResult {
    #[wasm_bindgen(js_name = hostHelloJson)]
    pub fn host_hello_json(&self) -> String {
        self.host_hello_json.clone()
    }

    #[wasm_bindgen(js_name = takeTransport)]
    pub fn take_transport(&mut self) -> Result<WasmTransport, JsValue> {
        self.transport
            .take()
            .ok_or_else(|| js_err("transport already taken"))
    }
}

fn vecs_to_js_array(items: Vec<Vec<u8>>) -> Array {
    let arr = Array::new_with_length(items.len() as u32);
    for (idx, item) in items.into_iter().enumerate() {
        let u8arr = Uint8Array::from(item.as_slice());
        arr.set(idx as u32, u8arr.into());
    }
    arr
}

/// Post-handshake Noise transport cipher and multiplexed frame reassembler for Web transports.
#[wasm_bindgen]
pub struct WasmTransport {
    codec: EncryptedFrameCodec,
}

#[wasm_bindgen]
impl WasmTransport {
    #[wasm_bindgen(js_name = encryptControlJson)]
    pub fn encrypt_control_json(&mut self, json: &str) -> Result<Array, JsValue> {
        let packets = self
            .codec
            .encrypt_framed(FrameType::ControlJson, json.as_bytes())
            .map_err(js_err)?;
        Ok(vecs_to_js_array(packets))
    }

    #[wasm_bindgen(js_name = encryptPing)]
    pub fn encrypt_ping(&mut self) -> Result<Array, JsValue> {
        let packets = self
            .codec
            .encrypt_framed(FrameType::Ping, &[])
            .map_err(js_err)?;
        Ok(vecs_to_js_array(packets))
    }

    #[wasm_bindgen(js_name = encryptPong)]
    pub fn encrypt_pong(&mut self, payload: &[u8]) -> Result<Array, JsValue> {
        let packets = self
            .codec
            .encrypt_framed(FrameType::Pong, payload)
            .map_err(js_err)?;
        Ok(vecs_to_js_array(packets))
    }

    #[wasm_bindgen(js_name = encryptStreamData)]
    pub fn encrypt_stream_data(&mut self, stream: u32, bytes: &[u8]) -> Result<Array, JsValue> {
        let packets = self
            .codec
            .encrypt_stream_framed(stream, FrameType::StreamData, bytes)
            .map_err(js_err)?;
        Ok(vecs_to_js_array(packets))
    }

    #[wasm_bindgen(js_name = encryptStreamWindowUpdate)]
    pub fn encrypt_stream_window_update(
        &mut self,
        stream: u32,
        credit_bytes: u32,
    ) -> Result<Array, JsValue> {
        let payload = encode_stream_window_update(credit_bytes);
        let packets = self
            .codec
            .encrypt_stream_framed(stream, FrameType::StreamWindowUpdate, &payload)
            .map_err(js_err)?;
        Ok(vecs_to_js_array(packets))
    }

    #[wasm_bindgen(js_name = encryptStreamClose)]
    pub fn encrypt_stream_close(
        &mut self,
        stream: u32,
        code: u16,
        reason: &str,
    ) -> Result<Array, JsValue> {
        let payload = StreamClosePayload {
            code,
            reason: reason.to_string(),
        }
        .encode()
        .map_err(js_err)?;

        let packets = self
            .codec
            .encrypt_stream_framed(stream, FrameType::StreamClose, &payload)
            .map_err(js_err)?;

        Ok(vecs_to_js_array(packets))
    }

    #[wasm_bindgen(js_name = encryptStreamControl)]
    pub fn encrypt_stream_control(&mut self, stream: u32, bytes: &[u8]) -> Result<Array, JsValue> {
        let packets = self
            .codec
            .encrypt_stream_framed(stream, FrameType::StreamControl, bytes)
            .map_err(js_err)?;
        Ok(vecs_to_js_array(packets))
    }

    /// Decrypts one encrypted Noise packet and returns `null` (incomplete fragment) or an event object:
    /// `{ kind: "control", json }`, `{ kind: "ping", bytes }`, `{ kind: "pong" }`,
    /// `{ kind: "stream_data", stream, bytes }`, `{ kind: "stream_window_update", stream, creditBytes }`,
    /// `{ kind: "stream_close", stream, code, reason }`, or `{ kind: "stream_control", stream, bytes }`.
    #[wasm_bindgen(js_name = decryptFrame)]
    pub fn decrypt_frame(&mut self, ciphertext: &[u8], now_ms: f64) -> Result<JsValue, JsValue> {
        let ms = if now_ms.is_finite() && now_ms >= 0.0 {
            now_ms as u64
        } else {
            0
        };

        let packet = self
            .codec
            .decrypt_packet_at_ms(ciphertext, ms)
            .map_err(js_err)?;

        match packet {
            DecodedTransportPacket::Incomplete => Ok(JsValue::NULL),
            DecodedTransportPacket::ControlJson(payload) => {
                let json = String::from_utf8(payload)
                    .map_err(|err| js_err(format!("invalid UTF-8 control JSON: {err}")))?;
                let obj = Object::new();
                Reflect::set(&obj, &"kind".into(), &"control".into())?;
                Reflect::set(&obj, &"json".into(), &json.into())?;
                Ok(obj.into())
            }
            DecodedTransportPacket::Ping(bytes) => {
                let obj = Object::new();
                Reflect::set(&obj, &"kind".into(), &"ping".into())?;

                Reflect::set(
                    &obj,
                    &"bytes".into(),
                    &Uint8Array::from(bytes.as_slice()).into(),
                )?;

                Ok(obj.into())
            }
            DecodedTransportPacket::Pong => {
                let obj = Object::new();
                Reflect::set(&obj, &"kind".into(), &"pong".into())?;
                Ok(obj.into())
            }
            DecodedTransportPacket::StreamData { stream, bytes } => {
                let obj = Object::new();
                Reflect::set(&obj, &"kind".into(), &"stream_data".into())?;
                Reflect::set(&obj, &"stream".into(), &(stream as f64).into())?;

                Reflect::set(
                    &obj,
                    &"bytes".into(),
                    &Uint8Array::from(bytes.as_slice()).into(),
                )?;

                Ok(obj.into())
            }
            DecodedTransportPacket::StreamWindowUpdate {
                stream,
                credit_bytes,
            } => {
                let obj = Object::new();
                Reflect::set(&obj, &"kind".into(), &"stream_window_update".into())?;
                Reflect::set(&obj, &"stream".into(), &(stream as f64).into())?;
                Reflect::set(&obj, &"creditBytes".into(), &(credit_bytes as f64).into())?;
                Ok(obj.into())
            }
            DecodedTransportPacket::StreamClose {
                stream,
                code,
                reason,
            } => {
                let obj = Object::new();
                Reflect::set(&obj, &"kind".into(), &"stream_close".into())?;
                Reflect::set(&obj, &"stream".into(), &(stream as f64).into())?;
                Reflect::set(&obj, &"code".into(), &(code as f64).into())?;
                Reflect::set(&obj, &"reason".into(), &reason.into())?;
                Ok(obj.into())
            }
            DecodedTransportPacket::StreamControl { stream, bytes } => {
                let obj = Object::new();
                Reflect::set(&obj, &"kind".into(), &"stream_control".into())?;
                Reflect::set(&obj, &"stream".into(), &(stream as f64).into())?;

                Reflect::set(
                    &obj,
                    &"bytes".into(),
                    &Uint8Array::from(bytes.as_slice()).into(),
                )?;

                Ok(obj.into())
            }
        }
    }
}

fn prepend_older_page_checked_inner(
    replica: &mut ChatViewReplica,
    page_json: &str,
    request_epoch: u64,
    expected_before_seq: usize,
) -> Result<String, String> {
    let page: ChatSnapshot =
        serde_json::from_str(page_json).map_err(|err| format!("invalid page snapshot: {err}"))?;

    let stream = match replica.stream_key() {
        TranscriptStreamKey::Main(_) => TranscriptStreamKey::Main(page.chat_id.clone()),
        TranscriptStreamKey::Subagent { subagent_id, .. } => TranscriptStreamKey::Subagent {
            chat_id: page.chat_id.clone(),
            subagent_id: subagent_id.clone(),
        },
    };

    let req = PagePrependRequest::from_snapshot(stream, request_epoch, expected_before_seq, page);

    let status = match replica.prepend_older_page_checked(req) {
        PrependOutcome::Prepended { .. } => "prepended",
        PrependOutcome::ReachedStart => "reached_start",
        PrependOutcome::Rejected(_) => "rejected",
    };

    Ok(status.to_string())
}

/// Client-side windowed chat/subagent replica producing grouped render payloads identical to iOS.
#[wasm_bindgen]
pub struct WasmChatReplica {
    replica: ChatViewReplica,
}

#[wasm_bindgen]
impl WasmChatReplica {
    #[wasm_bindgen(js_name = fromSnapshotJson)]
    pub fn from_snapshot_json(json: &str) -> Result<Self, JsValue> {
        let snapshot: ChatSnapshot =
            serde_json::from_str(json).map_err(|err| js_err(format!("invalid snapshot: {err}")))?;
        Ok(Self {
            replica: ChatViewReplica::from_snapshot(snapshot),
        })
    }

    #[wasm_bindgen(js_name = fromSubagentSnapshotJson)]
    pub fn from_subagent_snapshot_json(subagent_id: &str, json: &str) -> Result<Self, JsValue> {
        let snapshot: ChatSnapshot =
            serde_json::from_str(json).map_err(|err| js_err(format!("invalid snapshot: {err}")))?;

        Ok(Self {
            replica: ChatViewReplica::from_subagent_snapshot(
                SubagentId::from(subagent_id),
                snapshot,
            ),
        })
    }

    #[wasm_bindgen]
    pub fn revision(&self) -> f64 {
        self.replica.revision() as f64
    }

    #[wasm_bindgen]
    pub fn epoch(&self) -> f64 {
        self.replica.epoch() as f64
    }

    #[wasm_bindgen(js_name = startIndex)]
    pub fn start_index(&self) -> u32 {
        self.replica.cursor().start_index as u32
    }

    #[wasm_bindgen(js_name = hasOlderItems)]
    pub fn has_older_items(&self) -> bool {
        self.replica.has_older_items()
    }

    #[wasm_bindgen(js_name = rebindSubagent)]
    pub fn rebind_subagent(&mut self, from: &str, to: &str) -> bool {
        self.replica
            .rebind_subagent(&SubagentId::from(from), SubagentId::from(to))
    }

    /// Applies an incremental `ChatDelta` JSON and returns `"applied"`, `"stale"`, or `"gap"`.
    #[wasm_bindgen(js_name = applyDeltaJson)]
    pub fn apply_delta_json(&mut self, patch_json: &str) -> Result<String, JsValue> {
        let patch: ChatDelta = serde_json::from_str(patch_json)
            .map_err(|err| js_err(format!("invalid patch: {err}")))?;

        let status = match self.replica.apply_delta(&patch) {
            DeltaApplyOutcome::Applied => "applied",
            DeltaApplyOutcome::StaleIgnored => "stale",
            DeltaApplyOutcome::RevisionGap { .. } => "gap",
        };

        Ok(status.to_string())
    }

    #[wasm_bindgen(js_name = prependOlderPageJson)]
    pub fn prepend_older_page_json(&mut self, page_json: &str) -> Result<bool, JsValue> {
        let page: ChatSnapshot = serde_json::from_str(page_json)
            .map_err(|err| js_err(format!("invalid page snapshot: {err}")))?;
        Ok(self.replica.prepend_older_page(page))
    }

    /// Validates epoch, cursor, and contiguity before prepending an older page JSON.
    /// Returns `"prepended"`, `"reached_start"`, or `"rejected"`.
    #[wasm_bindgen(js_name = prependOlderPageCheckedJson)]
    pub fn prepend_older_page_checked_json(
        &mut self,
        page_json: &str,
        request_epoch: f64,
        expected_before_seq: u32,
    ) -> Result<String, JsValue> {
        if !request_epoch.is_finite() || request_epoch < 0.0 {
            return Err(js_err("requestEpoch must be a non-negative finite number"));
        }

        prepend_older_page_checked_inner(
            &mut self.replica,
            page_json,
            request_epoch as u64,
            expected_before_seq as usize,
        )
        .map_err(js_err)
    }

    #[wasm_bindgen(js_name = snapshotJson)]
    pub fn snapshot_json(&self) -> Result<String, JsValue> {
        serde_json::to_string(&self.replica.snapshot()).map_err(js_err)
    }

    #[wasm_bindgen(js_name = renderPayloadJson)]
    pub fn render_payload_json(
        &self,
        is_hibernated_preview: bool,
        is_loading: bool,
        error_message: Option<String>,
    ) -> String {
        render_chat_payload_json(
            self.replica.chat_id().as_str(),
            Some(&self.replica),
            is_hibernated_preview,
            is_loading,
            error_message.as_deref(),
        )
    }
}

fn step_chat_sync_inner(engine: &mut ChatSyncEngine, input_json: &str) -> Result<String, String> {
    let input: ChatSyncInput =
        serde_json::from_str(input_json).map_err(|err| format!("invalid ChatSyncInput: {err}"))?;
    let effects = engine.step(input);
    serde_json::to_string(&effects).map_err(|err| err.to_string())
}

fn step_subagent_sync_inner(
    engine: &mut SubagentSyncEngine,
    input_json: &str,
) -> Result<String, String> {
    let input: SubagentSyncInput = serde_json::from_str(input_json)
        .map_err(|err| format!("invalid SubagentSyncInput: {err}"))?;
    let effects = engine.step(input);
    serde_json::to_string(&effects).map_err(|err| err.to_string())
}

fn step_background_task_sync_inner(
    engine: &mut BackgroundTaskSyncEngine,
    input_json: &str,
) -> Result<String, String> {
    let input: BackgroundTaskSyncInput = serde_json::from_str(input_json)
        .map_err(|err| format!("invalid BackgroundTaskSyncInput: {err}"))?;
    let effects = engine.step(input);
    serde_json::to_string(&effects).map_err(|err| err.to_string())
}

fn step_catalog_sync_inner(
    engine: &mut HostCatalogSyncEngine,
    input_json: &str,
) -> Result<String, String> {
    let input: CatalogSyncInput = serde_json::from_str(input_json)
        .map_err(|err| format!("invalid CatalogSyncInput: {err}"))?;
    let effects = engine.step(input);
    serde_json::to_string(&effects).map_err(|err| err.to_string())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CrossHostFeedEntryDto<'a> {
    host_id: &'a str,
    host_name: &'a str,
    #[serde(flatten)]
    entry: &'a RemoteFeedEntry,
}

fn merged_feed_json_inner(
    engine: &HostCatalogSyncEngine,
    host_names_json: &str,
) -> Result<String, String> {
    let raw_names: HashMap<String, String> = serde_json::from_str(host_names_json)
        .map_err(|err| format!("invalid hostNames JSON: {err}"))?;
    let names: HashMap<DeviceId, String> = raw_names
        .into_iter()
        .map(|(k, v)| (DeviceId::from(k), v))
        .collect();

    let merged = engine.merged_feed(&names);

    let dtos: Vec<CrossHostFeedEntryDto<'_>> = merged
        .into_iter()
        .map(|item| CrossHostFeedEntryDto {
            host_id: item.host_id.as_str(),
            host_name: item.host_name,
            entry: item.entry,
        })
        .collect();

    serde_json::to_string(&dtos).map_err(|err| err.to_string())
}

fn record_dial_failure_inner(
    policy: &mut ConnectionRetryPolicy,
    failure_json: &str,
) -> Result<String, String> {
    let failure: DialFailureKind = serde_json::from_str(failure_json)
        .map_err(|err| format!("invalid DialFailureKind: {err}"))?;
    let decision = policy.record_failure(failure);
    serde_json::to_string(&decision).map_err(|err| err.to_string())
}

fn order_relay_urls_inner(relay_json: &str, preferred_url: Option<&str>) -> Result<String, String> {
    let relay: RemoteRelayHint = serde_json::from_str(relay_json)
        .map_err(|err| format!("invalid RemoteRelayHint: {err}"))?;
    let ordered = ordered_relay_urls(&relay, preferred_url);
    serde_json::to_string(&ordered).map_err(|err| err.to_string())
}

/// Sans-I/O single active chat sync engine exposed to the browser store via JSON effects.
#[wasm_bindgen]
pub struct WasmChatSyncEngine {
    engine: ChatSyncEngine,
}

#[wasm_bindgen]
impl WasmChatSyncEngine {
    #[wasm_bindgen(constructor)]
    pub fn new(initial_page_size: u32, older_page_size: u32) -> Self {
        Self {
            engine: ChatSyncEngine::new(SyncPageConfig {
                initial_page_size,
                older_page_size,
            }),
        }
    }

    #[wasm_bindgen(js_name = stepJson)]
    pub fn step_json(&mut self, input_json: &str) -> Result<String, JsValue> {
        step_chat_sync_inner(&mut self.engine, input_json).map_err(js_err)
    }

    #[wasm_bindgen(js_name = renderPayloadJson)]
    pub fn render_payload_json(&self) -> String {
        self.engine.render_payload_json()
    }

    #[wasm_bindgen(js_name = activeTargetJson)]
    pub fn active_target_json(&self) -> Option<String> {
        self.engine
            .active_target()
            .and_then(|target| serde_json::to_string(target).ok())
    }

    #[wasm_bindgen(js_name = isHibernatedPreview)]
    pub fn is_hibernated_preview(&self) -> bool {
        self.engine.is_hibernated_preview()
    }

    #[wasm_bindgen(js_name = isLoading)]
    pub fn is_loading(&self) -> bool {
        self.engine.is_loading()
    }

    #[wasm_bindgen(js_name = hasOlderItems)]
    pub fn has_older_items(&self) -> bool {
        self.engine
            .replica()
            .is_some_and(ChatViewReplica::has_older_items)
    }

    #[wasm_bindgen]
    pub fn epoch(&self) -> f64 {
        self.engine.epoch() as f64
    }

    #[wasm_bindgen]
    pub fn revision(&self) -> Option<f64> {
        self.engine.replica().map(|r| r.revision() as f64)
    }
}

/// Sans-I/O subagent transcript sync engine exposed to the browser store via JSON effects.
#[wasm_bindgen]
pub struct WasmSubagentSyncEngine {
    engine: SubagentSyncEngine,
}

#[wasm_bindgen]
impl WasmSubagentSyncEngine {
    #[wasm_bindgen(constructor)]
    pub fn new(initial_page_size: u32, older_page_size: u32) -> Self {
        Self {
            engine: SubagentSyncEngine::new(SyncPageConfig {
                initial_page_size,
                older_page_size,
            }),
        }
    }

    #[wasm_bindgen(js_name = stepJson)]
    pub fn step_json(&mut self, input_json: &str) -> Result<String, JsValue> {
        step_subagent_sync_inner(&mut self.engine, input_json).map_err(js_err)
    }

    #[wasm_bindgen(js_name = renderPayloadJson)]
    pub fn render_payload_json(&self) -> String {
        self.engine.render_payload_json()
    }

    #[wasm_bindgen(js_name = hasOlderItems)]
    pub fn has_older_items(&self) -> bool {
        self.engine.has_older_items()
    }
}

/// Sans-I/O background task output sync engine exposed to the browser store via JSON effects.
#[wasm_bindgen]
#[derive(Default)]
pub struct WasmBackgroundTaskSyncEngine {
    engine: BackgroundTaskSyncEngine,
}

#[wasm_bindgen]
impl WasmBackgroundTaskSyncEngine {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self::default()
    }

    #[wasm_bindgen(js_name = stepJson)]
    pub fn step_json(&mut self, input_json: &str) -> Result<String, JsValue> {
        step_background_task_sync_inner(&mut self.engine, input_json).map_err(js_err)
    }

    #[wasm_bindgen(js_name = snapshotJson)]
    pub fn snapshot_json(&self) -> String {
        self.engine.snapshot_json()
    }

    #[wasm_bindgen(js_name = isLoading)]
    pub fn is_loading(&self) -> bool {
        self.engine.is_loading()
    }

    #[wasm_bindgen(js_name = errorMessage)]
    pub fn error_message(&self) -> Option<String> {
        self.engine.error_message().map(str::to_string)
    }
}

/// Sans-I/O multi-host catalog and Task Feed sync engine exposed via JSON effects.
#[wasm_bindgen]
#[derive(Default)]
pub struct WasmHostCatalogSyncEngine {
    engine: HostCatalogSyncEngine,
}

#[wasm_bindgen]
impl WasmHostCatalogSyncEngine {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self::default()
    }

    #[wasm_bindgen(js_name = stepJson)]
    pub fn step_json(&mut self, input_json: &str) -> Result<String, JsValue> {
        step_catalog_sync_inner(&mut self.engine, input_json).map_err(js_err)
    }

    #[wasm_bindgen(js_name = hostDataJson)]
    pub fn host_data_json(&self, host_id: &str) -> Option<String> {
        self.engine
            .host(&DeviceId::from(host_id))
            .and_then(|entry| serde_json::to_string(&entry.to_cached_catalog()).ok())
    }

    #[wasm_bindgen(js_name = isHostSyncing)]
    pub fn is_host_syncing(&self, host_id: &str) -> bool {
        self.engine.is_host_syncing(&DeviceId::from(host_id))
    }

    #[wasm_bindgen(js_name = isChatHibernated)]
    pub fn is_chat_hibernated(&self, host_id: &str, chat_id: &str) -> bool {
        self.engine
            .is_chat_hibernated(&DeviceId::from(host_id), &ChatId::from(chat_id))
    }

    #[wasm_bindgen(js_name = mergedFeedJson)]
    pub fn merged_feed_json(&self, host_names_json: &str) -> Result<String, JsValue> {
        merged_feed_json_inner(&self.engine, host_names_json).map_err(js_err)
    }
}

/// Shared reconnect backoff and preface-drop retry policy for browser host clients.
#[wasm_bindgen]
#[derive(Default)]
pub struct WasmConnectionRetryPolicy {
    policy: ConnectionRetryPolicy,
}

#[wasm_bindgen]
impl WasmConnectionRetryPolicy {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self::default()
    }

    #[wasm_bindgen(js_name = dialStateJson)]
    pub fn dial_state_json(&self) -> String {
        serde_json::to_string(&self.policy.dial_state())
            .unwrap_or_else(|_| r#"{"status":"connecting"}"#.to_string())
    }

    #[wasm_bindgen(js_name = onConnected)]
    pub fn on_connected(&mut self) {
        self.policy.on_connected();
    }

    #[wasm_bindgen(js_name = resetAttempt)]
    pub fn reset_attempt(&mut self) {
        self.policy.reset_attempt();
    }

    #[wasm_bindgen(js_name = recordFailureJson)]
    pub fn record_failure_json(&mut self, failure_json: &str) -> Result<String, JsValue> {
        record_dial_failure_inner(&mut self.policy, failure_json).map_err(js_err)
    }
}

/// Deduplicates and orders relay URLs with optional sticky preferred URL first.
#[wasm_bindgen(js_name = orderRelayUrlsJson)]
pub fn order_relay_urls_json(
    relay_json: &str,
    preferred_url: Option<String>,
) -> Result<String, JsValue> {
    order_relay_urls_inner(relay_json, preferred_url.as_deref()).map_err(js_err)
}

/// Serializes canonical v3 remote transport close codes, timeouts, and buffer caps as JSON.
#[wasm_bindgen(js_name = transportConstantsJson)]
pub fn transport_constants_json() -> String {
    serde_json::to_string(&TransportConstants::default()).unwrap_or_else(|_| "{}".to_string())
}

/// Classifies a WebSocket close code into `wsCloseKind`, `isTerminal`, `retryFailureKind`,
/// and `dialErrorKind`.
#[wasm_bindgen(js_name = classifyWsCloseCodeJson)]
pub fn classify_ws_close_code_json(
    code: u16,
    reason: Option<String>,
    after_preface: Option<bool>,
) -> String {
    let classification = classify_ws_close(
        code,
        reason.as_deref().unwrap_or(""),
        after_preface.unwrap_or(false),
    );
    serde_json::to_string(&classification).unwrap_or_else(|_| "{}".to_string())
}

/// Returns the ranking priority for a snake_case `DialErrorKind` string (`0` when unrecognized).
#[wasm_bindgen(js_name = dialErrorPriority)]
pub fn dial_error_priority_wasm(kind: &str) -> u8 {
    let deserializer = StrDeserializer::<DeValueError>::new(kind);

    match DialErrorKind::deserialize(deserializer) {
        Ok(parsed) => dial_error_priority(parsed),
        Err(_) => 0,
    }
}

fn merge_host_hello_endpoints_inner(
    current_json: &str,
    hello_json: &str,
) -> Result<String, String> {
    let current: PairedHostEndpoints = serde_json::from_str(current_json)
        .map_err(|err| format!("invalid PairedHostEndpoints JSON: {err}"))?;
    let hello: RemoteHostHello = serde_json::from_str(hello_json)
        .map_err(|err| format!("invalid RemoteHostHello JSON: {err}"))?;
    let merged = merge_host_hello_endpoints(&current, &hello);
    serde_json::to_string(&merged).map_err(|err| err.to_string())
}

/// Merges endpoints reported by `RemoteHostHello` into current `PairedHostEndpoints` JSON.
#[wasm_bindgen(js_name = mergeHostHelloEndpointsJson)]
pub fn merge_host_hello_endpoints_json(
    current_json: &str,
    hello_json: &str,
) -> Result<String, JsValue> {
    merge_host_hello_endpoints_inner(current_json, hello_json).map_err(js_err)
}

fn non_negative_u64(value: f64) -> u64 {
    if value.is_finite() && value >= 0.0 {
        value as u64
    } else {
        0
    }
}

/// Allocates a strictly increasing `hello_ms` value floored at `1`.
#[wasm_bindgen(js_name = allocateMonotonicHelloMs)]
pub fn allocate_monotonic_hello_ms_wasm(prev_ms: f64, now_ms: f64) -> f64 {
    allocate_monotonic_hello_ms(non_negative_u64(prev_ms), non_negative_u64(now_ms)) as f64
}

fn compute_push_fingerprint_inner(
    token: &str,
    kinds_json: &str,
    environment: &str,
    relay_urls_json: &str,
) -> Result<String, String> {
    let kinds: Vec<RemotePushType> = serde_json::from_str(kinds_json)
        .map_err(|err| format!("invalid RemotePushType[] JSON: {err}"))?;
    let env = RemotePushEnvironment::parse(environment.trim())
        .ok_or_else(|| format!("invalid RemotePushEnvironment: {environment}"))?;
    let relay_urls: Vec<String> = serde_json::from_str(relay_urls_json)
        .map_err(|err| format!("invalid relay URLs JSON: {err}"))?;

    Ok(compute_push_registration_fingerprint(
        token,
        &kinds,
        env,
        &relay_urls,
    ))
}

/// Computes a deterministic SHA-256 hex push registration fingerprint shared with mobile clients.
#[wasm_bindgen(js_name = computePushFingerprintJson)]
pub fn compute_push_fingerprint_json(
    token: &str,
    kinds_json: &str,
    environment: &str,
    relay_urls_json: &str,
) -> Result<String, JsValue> {
    compute_push_fingerprint_inner(token, kinds_json, environment, relay_urls_json).map_err(js_err)
}

fn plan_push_registration_inner(input_json: &str) -> Result<String, String> {
    let input: PushRegistrationPlanInput = serde_json::from_str(input_json)
        .map_err(|err| format!("invalid PushRegistrationPlanInput JSON: {err}"))?;
    let plan = input.evaluate();
    serde_json::to_string(&plan).map_err(|err| err.to_string())
}

/// Evaluates a `PushRegistrationPlanInput` JSON payload into a `PushRegistrationPlan` JSON result.
#[wasm_bindgen(js_name = planPushRegistrationJson)]
pub fn plan_push_registration_json(input_json: &str) -> Result<String, JsValue> {
    plan_push_registration_inner(input_json).map_err(js_err)
}

/// Returns whether `text` ends at a valid leading boundary before an inline `@` or `$` token
/// (treating an empty prefix as a valid start-of-input boundary).
#[wasm_bindgen(js_name = isInlineSigilBoundary)]
pub fn is_inline_sigil_boundary_wasm(text: &str) -> bool {
    text.chars()
        .next_back()
        .is_none_or(is_inline_sigil_boundary)
}

/// Resolves a canonical provider logo key from a provider type, icon hint, or display name.
#[wasm_bindgen(js_name = normalizeProviderLogoKey)]
pub fn normalize_provider_logo_key_wasm(raw: &str) -> Option<String> {
    resolve_icon_key(raw).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use nmd_remote_core::protocol::{REMOTE_PROTOCOL_MAJOR, RemoteDevicePlatform, RemoteHostHello};
    use nmd_remote_core::{
        NoiseHandshake, STREAM_CLOSE_OK, build_noise_prologue, decode_init_packet,
    };

    use super::*;

    #[test]
    fn wasm_handshake_and_transport_interoperate_with_native_host() {
        let host_key = DeviceKey::generate().unwrap();
        let client_key = DeviceKey::generate().unwrap();
        let psk = PairingUri::generate_psk().unwrap();
        let psk_b64 = STANDARD.encode(psk);

        let mut client_hs = new_client_handshake(
            client_key.clone(),
            &host_key.public_key_b64(),
            Some(&psk_b64),
        )
        .unwrap();

        let client_hello = RemoteClientHello {
            device_name: "Chrome on macOS".to_string(),
            platform: RemoteDevicePlatform::Web,
            app_version: "4.0.0-web".to_string(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            hello_ms: 1_700_000_000_000,
            capabilities: Vec::new(),
            host_offer: None,
            catalog_cursor: None,
            resume: None,
            initial_attach: None,
        };

        let init_packet = client_hs.build_init_packet(&client_hello).unwrap();
        let (pref, msg1) = decode_init_packet(&init_packet).unwrap();
        let prologue = build_noise_prologue(pref.ty, &pref.encode()).unwrap();

        let mut host_hs = NoiseHandshake::responder_ikpsk1(&host_key, &psk, &prologue).unwrap();
        let recv_hello_bytes = host_hs.read_message(msg1).unwrap();
        let recv_hello: RemoteClientHello = serde_json::from_slice(&recv_hello_bytes).unwrap();
        assert_eq!(recv_hello.platform, RemoteDevicePlatform::Web);
        assert_eq!(
            host_hs.remote_static_public().unwrap(),
            *client_key.public_bytes()
        );

        let host_hello = RemoteHostHello {
            host_id: host_key.device_id(),
            host_name: "Studio".to_string(),
            platform: RemoteDevicePlatform::Macos,
            app_version: "4.0.0".to_string(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            lan_addresses: vec!["192.168.1.20:47470".to_string()],
            lan_wt_cert_hashes: vec![URL_SAFE_NO_PAD.encode([0x33u8; 32])],
            lan_wss_urls: Vec::new(),
            relay: None,
            capabilities: Vec::new(),
            mutual_accepted: false,
            session_id: None,
            resumed: false,
        };

        let msg2 = host_hs
            .write_message(&serde_json::to_vec(&host_hello).unwrap())
            .unwrap();
        let (parsed_host_hello, client_tx) = client_hs.finish(&msg2).unwrap();
        let host_tx = host_hs.into_transport().unwrap();
        assert_eq!(parsed_host_hello, host_hello);
        let mut client_transport = EncryptedFrameCodec::new(client_tx);
        let mut host_transport = EncryptedFrameCodec::new(host_tx);

        // Large repetitive control JSON compresses cleanly into a single Noise packet.
        let big_json = format!(r#"{{"kind":"request","payload":"{}"}}"#, "x".repeat(90_000));
        let packets = client_transport
            .encrypt_framed(FrameType::ControlJson, big_json.as_bytes())
            .unwrap();
        assert_eq!(packets.len(), 1);
        assert!(packets[0].len() < 1024);
        let mut received = None;

        for pkt in packets {
            match host_transport.decrypt_packet_at_ms(&pkt, 1000).unwrap() {
                DecodedTransportPacket::Incomplete => {}
                DecodedTransportPacket::ControlJson(bytes) => {
                    received = Some(String::from_utf8(bytes).unwrap());
                }
                _ => panic!("unexpected event kind"),
            }
        }

        assert_eq!(received.as_deref(), Some(big_json.as_str()));

        // Multiplexed stream transfer roundtrip spanning multiple Noise fragments.
        let blob = vec![0xabu8; 150_000];
        let stream_packets = host_transport
            .encrypt_stream_framed(2, FrameType::StreamData, &blob)
            .unwrap();
        assert!(stream_packets.len() >= 3);
        let mut got_blob = None;

        for pkt in stream_packets {
            match client_transport.decrypt_packet_at_ms(&pkt, 2000).unwrap() {
                DecodedTransportPacket::Incomplete => {}
                DecodedTransportPacket::StreamData { stream, bytes } => {
                    assert_eq!(stream, 2);
                    got_blob = Some(bytes);
                }
                _ => panic!("unexpected stream event"),
            }
        }

        assert_eq!(got_blob.as_deref(), Some(blob.as_slice()));

        let close_payload = StreamClosePayload {
            code: STREAM_CLOSE_OK,
            reason: "done".to_string(),
        }
        .encode()
        .unwrap();

        let close_pkts = host_transport
            .encrypt_stream_framed(2, FrameType::StreamClose, &close_payload)
            .unwrap();

        assert_eq!(
            client_transport
                .decrypt_packet_at_ms(&close_pkts[0], 2001)
                .unwrap(),
            DecodedTransportPacket::StreamClose {
                stream: 2,
                code: STREAM_CLOSE_OK,
                reason: "done".to_string(),
            }
        );
    }
}
