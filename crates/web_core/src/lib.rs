//! WebAssembly bridge exposing NiuMaDev v3 Noise cryptography, framing, pairing,
//! chat replica state projection, and diff computation to the Cloudflare Pages SPA.

use std::fmt::Write as _;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use js_sys::{Array, Object, Reflect, Uint8Array};
use nmd_base::id::DeviceId;
use nmd_protocol::chat::{ChatPatch, ChatSnapshot};
use nmd_remote_core::protocol::{RemoteClientHello, RemoteHostHello, RemoteRelayHint};
use nmd_remote_core::{
    BinaryTransferAssembler, ChatViewReplica, DeviceKey, FrameKind, FrameReassembler,
    NoiseHandshake, NoiseTransport, PREFACE_LEN, PairingUri, PatchApplyOutcome, Preface,
    PrefaceKind, build_noise_prologue, compute_diff_payload_json, decode_frame,
    decode_public_key_b64, encode_binary_chunks, encode_frames, encode_public_key_b64,
    format_grouped_device_id, open_push_payload, render_chat_payload_json,
    render_subagent_rows_json,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use wasm_bindgen::prelude::*;
use zeroize::{Zeroize, Zeroizing};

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
    let key_vec = STANDARD
        .decode(key_b64.trim())
        .map_err(|_| js_err("invalid base64 push key"))?;

    let key: [u8; 32] = key_vec
        .try_into()
        .map_err(|_| js_err("push key must be 32 bytes"))?;

    let payload = open_push_payload(&key, &DeviceId::from(host_id), sealed_b64).map_err(js_err)?;

    serde_json::to_string(&payload).map_err(js_err)
}

struct HandshakeCore {
    local_key: DeviceKey,
    host_public_key: [u8; 32],
    psk: Option<[u8; 32]>,
    offer: Preface,
    offer_bytes: [u8; PREFACE_LEN],
    noise: Option<NoiseHandshake>,
}

impl Drop for HandshakeCore {
    fn drop(&mut self) {
        if let Some(psk) = self.psk.as_mut() {
            psk.zeroize();
        }
    }
}

impl HandshakeCore {
    fn new(
        local_key: DeviceKey,
        host_pub_b64: &str,
        psk_b64: Option<&str>,
    ) -> Result<Self, String> {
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

        let offer = if psk.is_some() {
            Preface::pairing_offer()
        } else {
            Preface::channel_offer()
        };

        let offer_bytes = offer.encode();

        Ok(Self {
            local_key,
            host_public_key,
            psk,
            offer,
            offer_bytes,
            noise: None,
        })
    }

    fn process_answer(
        &mut self,
        answer_raw: &[u8],
        client_hello_json: &str,
    ) -> Result<Vec<u8>, String> {
        let answer = Preface::decode(answer_raw).map_err(|err| err.to_string())?;

        if answer.kind == PrefaceKind::Rejected {
            return Err(format!("version_mismatch:{}", answer.major));
        }

        if answer.kind != self.offer.kind {
            return Err("preface kind mismatch".to_string());
        }

        let answer_bytes = answer.encode();

        let prologue = build_noise_prologue(self.offer.kind, &self.offer_bytes, &answer_bytes)
            .map_err(|err| err.to_string())?;

        // Validate the client hello schema before sealing msg1.
        let hello: RemoteClientHello = serde_json::from_str(client_hello_json)
            .map_err(|err| format!("invalid RemoteClientHello JSON: {err}"))?;

        let hello_bytes = serde_json::to_vec(&hello).map_err(|err| err.to_string())?;

        let mut noise = match &self.psk {
            Some(psk) => NoiseHandshake::initiator_ikpsk1(
                &self.local_key,
                &self.host_public_key,
                psk,
                &prologue,
            ),
            None => NoiseHandshake::initiator_ik(&self.local_key, &self.host_public_key, &prologue),
        }
        .map_err(|err| err.to_string())?;

        let msg1 = noise
            .write_message(&hello_bytes)
            .map_err(|err| err.to_string())?;

        self.noise = Some(noise);

        Ok(msg1)
    }

    fn finish(&mut self, msg2: &[u8]) -> Result<(RemoteHostHello, NoiseTransport), String> {
        let mut noise = self
            .noise
            .take()
            .ok_or_else(|| "handshake preface not completed".to_string())?;

        let raw = noise.read_message(msg2).map_err(|err| err.to_string())?;

        let host_hello: RemoteHostHello = serde_json::from_slice(&raw)
            .map_err(|err| format!("invalid RemoteHostHello payload: {err}"))?;

        let transport = noise.into_transport().map_err(|err| err.to_string())?;

        Ok((host_hello, transport))
    }
}

/// Drives the client side of the v3 Preface + 1-RTT Noise IK / IKpsk1 handshake.
#[wasm_bindgen]
pub struct WasmHandshake {
    core: HandshakeCore,
}

#[wasm_bindgen]
impl WasmHandshake {
    #[wasm_bindgen(js_name = newChannel)]
    pub fn new_channel(device_key: &WasmDeviceKey, host_pub_b64: &str) -> Result<Self, JsValue> {
        let core =
            HandshakeCore::new(device_key.inner.clone(), host_pub_b64, None).map_err(js_err)?;

        Ok(Self { core })
    }

    #[wasm_bindgen(js_name = newPairing)]
    pub fn new_pairing(
        device_key: &WasmDeviceKey,
        host_pub_b64: &str,
        psk_b64: &str,
    ) -> Result<Self, JsValue> {
        let core = HandshakeCore::new(device_key.inner.clone(), host_pub_b64, Some(psk_b64))
            .map_err(js_err)?;

        Ok(Self { core })
    }

    #[wasm_bindgen(js_name = prefaceOffer)]
    pub fn preface_offer(&self) -> Vec<u8> {
        self.core.offer_bytes.to_vec()
    }

    #[wasm_bindgen(js_name = processPrefaceAnswer)]
    pub fn process_preface_answer(
        &mut self,
        answer_bytes: &[u8],
        client_hello_json: &str,
    ) -> Result<Vec<u8>, JsValue> {
        self.core
            .process_answer(answer_bytes, client_hello_json)
            .map_err(js_err)
    }

    #[wasm_bindgen]
    pub fn finish(&mut self, msg2_bytes: &[u8]) -> Result<WasmHandshakeResult, JsValue> {
        let (host_hello, transport) = self.core.finish(msg2_bytes).map_err(js_err)?;
        let host_hello_json = serde_json::to_string(&host_hello).map_err(js_err)?;

        Ok(WasmHandshakeResult {
            host_hello_json,
            transport: Some(WasmTransport {
                core: TransportCore::new(transport),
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

enum DecodedTransportEvent {
    Incomplete,
    ControlJson(String),
    Ping(Vec<u8>),
    Pong,
    Binary { transfer_id: u64, bytes: Vec<u8> },
}

struct TransportCore {
    noise: NoiseTransport,
    reassembler: FrameReassembler,
    binary_assembler: BinaryTransferAssembler,
}

impl TransportCore {
    fn new(noise: NoiseTransport) -> Self {
        Self {
            noise,
            reassembler: FrameReassembler::new(),
            binary_assembler: BinaryTransferAssembler::new(),
        }
    }

    fn encrypt_framed(&mut self, kind: FrameKind, payload: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        let frames = encode_frames(0, kind, payload).map_err(|err| err.to_string())?;

        let mut out = Vec::with_capacity(frames.len());

        for plain in frames {
            let ct = self.noise.encrypt(&plain).map_err(|err| err.to_string())?;

            out.push(ct);
        }

        Ok(out)
    }

    fn encrypt_binary(&mut self, transfer_id: u64, bytes: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        let chunks = encode_binary_chunks(transfer_id, bytes).map_err(|err| err.to_string())?;

        let mut out = Vec::with_capacity(chunks.len());

        for chunk in chunks {
            let frames =
                encode_frames(0, FrameKind::BinaryChunk, &chunk).map_err(|err| err.to_string())?;

            for plain in frames {
                let ct = self.noise.encrypt(&plain).map_err(|err| err.to_string())?;

                out.push(ct);
            }
        }

        Ok(out)
    }

    fn decrypt_frame(
        &mut self,
        ciphertext: &[u8],
        now_ms: u64,
    ) -> Result<DecodedTransportEvent, String> {
        let plaintext = self
            .noise
            .decrypt(ciphertext)
            .map_err(|err| err.to_string())?;

        let frame = decode_frame(&plaintext).map_err(|err| err.to_string())?;

        let Some((stream, kind, payload)) = self
            .reassembler
            .push_at_ms(frame, now_ms)
            .map_err(|err| err.to_string())?
        else {
            return Ok(DecodedTransportEvent::Incomplete);
        };

        if stream != 0 {
            return Err(format!("unexpected stream {stream}"));
        }

        match kind {
            FrameKind::Ping => Ok(DecodedTransportEvent::Ping(payload)),
            FrameKind::Pong => Ok(DecodedTransportEvent::Pong),
            FrameKind::ControlJson => {
                let json = String::from_utf8(payload)
                    .map_err(|err| format!("invalid UTF-8 control JSON: {err}"))?;

                Ok(DecodedTransportEvent::ControlJson(json))
            }
            FrameKind::BinaryChunk => {
                match self
                    .binary_assembler
                    .push_chunk_at_ms(&payload, now_ms)
                    .map_err(|err| err.to_string())?
                {
                    Some((transfer_id, bytes)) => {
                        Ok(DecodedTransportEvent::Binary { transfer_id, bytes })
                    }
                    None => Ok(DecodedTransportEvent::Incomplete),
                }
            }
        }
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
    core: TransportCore,
}

#[wasm_bindgen]
impl WasmTransport {
    #[wasm_bindgen(js_name = encryptControlJson)]
    pub fn encrypt_control_json(&mut self, json: &str) -> Result<Array, JsValue> {
        let packets = self
            .core
            .encrypt_framed(FrameKind::ControlJson, json.as_bytes())
            .map_err(js_err)?;

        Ok(vecs_to_js_array(packets))
    }

    #[wasm_bindgen(js_name = encryptPing)]
    pub fn encrypt_ping(&mut self) -> Result<Array, JsValue> {
        let packets = self
            .core
            .encrypt_framed(FrameKind::Ping, &[])
            .map_err(js_err)?;

        Ok(vecs_to_js_array(packets))
    }

    #[wasm_bindgen(js_name = encryptPong)]
    pub fn encrypt_pong(&mut self, payload: &[u8]) -> Result<Array, JsValue> {
        let packets = self
            .core
            .encrypt_framed(FrameKind::Pong, payload)
            .map_err(js_err)?;

        Ok(vecs_to_js_array(packets))
    }

    #[wasm_bindgen(js_name = encryptBinaryTransfer)]
    pub fn encrypt_binary_transfer(
        &mut self,
        transfer_id: f64,
        bytes: &[u8],
    ) -> Result<Array, JsValue> {
        if !transfer_id.is_finite() || transfer_id < 0.0 {
            return Err(js_err("transferId must be a non-negative finite number"));
        }

        let packets = self
            .core
            .encrypt_binary(transfer_id as u64, bytes)
            .map_err(js_err)?;

        Ok(vecs_to_js_array(packets))
    }

    /// Decrypts one encrypted Noise packet and returns `null` (incomplete fragment) or an event object:
    /// `{ kind: "control", json }`, `{ kind: "ping", bytes }`, `{ kind: "pong" }`,
    /// or `{ kind: "binary", transferId, bytes }`.
    #[wasm_bindgen(js_name = decryptFrame)]
    pub fn decrypt_frame(&mut self, ciphertext: &[u8], now_ms: f64) -> Result<JsValue, JsValue> {
        let ms = if now_ms.is_finite() && now_ms >= 0.0 {
            now_ms as u64
        } else {
            0
        };

        let event = self.core.decrypt_frame(ciphertext, ms).map_err(js_err)?;

        match event {
            DecodedTransportEvent::Incomplete => Ok(JsValue::NULL),
            DecodedTransportEvent::ControlJson(json) => {
                let obj = Object::new();

                Reflect::set(&obj, &"kind".into(), &"control".into())?;
                Reflect::set(&obj, &"json".into(), &json.into())?;

                Ok(obj.into())
            }
            DecodedTransportEvent::Ping(bytes) => {
                let obj = Object::new();

                Reflect::set(&obj, &"kind".into(), &"ping".into())?;

                Reflect::set(
                    &obj,
                    &"bytes".into(),
                    &Uint8Array::from(bytes.as_slice()).into(),
                )?;

                Ok(obj.into())
            }
            DecodedTransportEvent::Pong => {
                let obj = Object::new();

                Reflect::set(&obj, &"kind".into(), &"pong".into())?;

                Ok(obj.into())
            }
            DecodedTransportEvent::Binary { transfer_id, bytes } => {
                let obj = Object::new();

                Reflect::set(&obj, &"kind".into(), &"binary".into())?;
                Reflect::set(&obj, &"transferId".into(), &(transfer_id as f64).into())?;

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

    #[wasm_bindgen]
    pub fn revision(&self) -> f64 {
        self.replica.revision() as f64
    }

    #[wasm_bindgen(js_name = startIndex)]
    pub fn start_index(&self) -> u32 {
        self.replica.cursor().start_index as u32
    }

    #[wasm_bindgen(js_name = hasOlderItems)]
    pub fn has_older_items(&self) -> bool {
        self.replica.has_older_items()
    }

    /// Applies an incremental `ChatPatch` JSON and returns `"applied"`, `"stale"`, or `"gap"`.
    #[wasm_bindgen(js_name = applyPatchJson)]
    pub fn apply_patch_json(&mut self, patch_json: &str) -> Result<String, JsValue> {
        let patch: ChatPatch = serde_json::from_str(patch_json)
            .map_err(|err| js_err(format!("invalid patch: {err}")))?;

        let status = match self.replica.apply_patch(&patch) {
            PatchApplyOutcome::Applied => "applied",
            PatchApplyOutcome::StaleIgnored => "stale",
            PatchApplyOutcome::RevisionGap { .. } => "gap",
        };

        Ok(status.to_string())
    }

    #[wasm_bindgen(js_name = prependOlderPageJson)]
    pub fn prepend_older_page_json(&mut self, page_json: &str) -> Result<bool, JsValue> {
        let page: ChatSnapshot = serde_json::from_str(page_json)
            .map_err(|err| js_err(format!("invalid page snapshot: {err}")))?;

        let loaded = !page.items.is_empty();

        self.replica.prepend_older_page(page);

        Ok(loaded)
    }

    #[wasm_bindgen(js_name = snapshotJson)]
    pub fn snapshot_json(&self) -> Result<String, JsValue> {
        serde_json::to_string(self.replica.snapshot()).map_err(js_err)
    }

    #[wasm_bindgen(js_name = renderPayloadJson)]
    pub fn render_payload_json(
        &self,
        is_hibernated_preview: bool,
        is_loading: bool,
        error_message: Option<String>,
    ) -> String {
        render_chat_payload_json(
            self.replica.snapshot().chat_id.as_str(),
            Some(&self.replica),
            is_hibernated_preview,
            is_loading,
            error_message.as_deref(),
        )
    }

    #[wasm_bindgen(js_name = renderSubagentRowsJson)]
    pub fn render_subagent_rows_json(&self) -> String {
        render_subagent_rows_json(&self.replica)
    }
}

#[cfg(test)]
mod tests {
    use nmd_remote_core::negotiate_preface;
    use nmd_remote_core::protocol::{REMOTE_PROTOCOL_MAJOR, RemoteDevicePlatform};

    use super::*;

    #[test]
    fn wasm_handshake_and_transport_interoperate_with_native_host() {
        let host_key = DeviceKey::generate().unwrap();
        let client_key = DeviceKey::generate().unwrap();
        let psk = PairingUri::generate_psk().unwrap();
        let psk_b64 = STANDARD.encode(psk);

        let mut client_hs = HandshakeCore::new(
            client_key.clone(),
            &host_key.public_key_b64(),
            Some(&psk_b64),
        )
        .unwrap();

        let offer_bytes = client_hs.offer_bytes;
        let offer = Preface::decode(&offer_bytes).unwrap();
        let answer = negotiate_preface(offer).unwrap();
        let answer_bytes = answer.encode();
        let prologue = build_noise_prologue(offer.kind, &offer_bytes, &answer_bytes).unwrap();

        let client_hello = RemoteClientHello {
            device_name: "Chrome on macOS".to_string(),
            platform: RemoteDevicePlatform::Web,
            app_version: "3.0.0-web".to_string(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            hello_ms: 1_700_000_000_000,
        };

        let msg1 = client_hs
            .process_answer(
                &answer_bytes,
                &serde_json::to_string(&client_hello).unwrap(),
            )
            .unwrap();

        let mut host_hs = NoiseHandshake::responder_ikpsk1(&host_key, &psk, &prologue).unwrap();

        let recv_hello_bytes = host_hs.read_message(&msg1).unwrap();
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
            app_version: "3.0.0".to_string(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            lan_addresses: vec!["192.168.1.20:47470".to_string()],
            lan_wt_cert_hashes: vec![URL_SAFE_NO_PAD.encode([0x33u8; 32])],
            lan_wss_urls: Vec::new(),
            relay: None,
        };

        let msg2 = host_hs
            .write_message(&serde_json::to_vec(&host_hello).unwrap())
            .unwrap();

        let (parsed_host_hello, client_tx) = client_hs.finish(&msg2).unwrap();
        let host_tx = host_hs.into_transport().unwrap();

        assert_eq!(parsed_host_hello, host_hello);

        let mut client_transport = TransportCore::new(client_tx);
        let mut host_transport = TransportCore::new(host_tx);

        // Large control JSON spanning multiple Noise fragments.
        let big_json = format!(r#"{{"kind":"request","payload":"{}"}}"#, "x".repeat(90_000));

        let packets = client_transport
            .encrypt_framed(FrameKind::ControlJson, big_json.as_bytes())
            .unwrap();

        assert!(packets.len() >= 2);

        let mut received = None;

        for pkt in packets {
            match host_transport.decrypt_frame(&pkt, 1000).unwrap() {
                DecodedTransportEvent::Incomplete => {}
                DecodedTransportEvent::ControlJson(text) => received = Some(text),
                _ => panic!("unexpected event kind"),
            }
        }

        assert_eq!(received.as_deref(), Some(big_json.as_str()));

        // Binary chunk transfer roundtrip.
        let blob = vec![0xabu8; 150_000];
        let bin_packets = host_transport.encrypt_binary(42, &blob).unwrap();

        let mut got_blob = None;

        for pkt in bin_packets {
            match client_transport.decrypt_frame(&pkt, 2000).unwrap() {
                DecodedTransportEvent::Incomplete => {}
                DecodedTransportEvent::Binary { transfer_id, bytes } => {
                    assert_eq!(transfer_id, 42);

                    got_blob = Some(bytes);
                }
                _ => panic!("unexpected binary event"),
            }
        }

        assert_eq!(got_blob.as_deref(), Some(blob.as_slice()));
    }

    #[test]
    fn parse_pairing_uri_supports_web_fragment_links() {
        let host_key = DeviceKey::generate().unwrap();
        let psk = PairingUri::generate_psk().unwrap();

        let uri = PairingUri {
            host_id: host_key.device_id(),
            host_public_key: *host_key.public_bytes(),
            psk,
            host_name: "Workstation".to_string(),
            lan_addresses: vec!["10.0.0.5:47470".to_string()],
            lan_wt_cert_hashes: vec![URL_SAFE_NO_PAD.encode([0x11u8; 32])],
            lan_wss_urls: Vec::new(),
            relay: None,
        };

        let web_url = uri.to_web_url("https://nmd.f32.io").unwrap();
        let json_out = parse_pairing_uri_inner(&web_url).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json_out).unwrap();

        assert_eq!(val["hostId"], host_key.device_id().as_str());
        assert_eq!(val["lanWtCertHashes"][0], uri.lan_wt_cert_hashes[0]);
    }
}
