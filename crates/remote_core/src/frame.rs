use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::mem;
use std::str::from_utf8;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;

use crate::error::RemoteCoreError;
use crate::noise::MAX_NOISE_PLAINTEXT;

pub const FRAME_HEADER_LEN: usize = 6;
pub const FLAG_MORE: u8 = 0x01;
pub const FLAG_COMPRESSED: u8 = 0x02;
const KNOWN_FLAGS_MASK: u8 = FLAG_MORE | FLAG_COMPRESSED;

pub const COMPRESS_MIN_BYTES: usize = 512;
const DEFLATE_LEVEL: u32 = 3;

pub const MAX_FRAME_PAYLOAD: usize = MAX_NOISE_PLAINTEXT - FRAME_HEADER_LEN;
pub const MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_TOTAL_PENDING_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_PENDING_STREAMS: usize = 16;
pub const MAX_FRAGMENTS_PER_MESSAGE: usize = 1024;
pub const PARTIAL_TIMEOUT_MS: u64 = 60_000;
pub const MAX_BINARY_TRANSFER_BYTES: usize = 16 * 1024 * 1024;

pub const STREAM_WINDOW_UPDATE_LEN: usize = 4;
pub const STREAM_CLOSE_MAX_REASON_BYTES: usize = 4096;
pub const STREAM_CLOSE_OK: u16 = 0;
pub const STREAM_CLOSE_CANCELLED: u16 = 1;
pub const STREAM_CLOSE_ERROR: u16 = 2;
pub const DEFAULT_STREAM_WINDOW_BYTES: u32 = 1024 * 1024;
pub const STREAM_WINDOW_REFILL_THRESHOLD: u32 = 256 * 1024;

/// Smaller stream credit window for Relay paths to prevent Relay bufferbloat on 500 Kbps–2 Mbps
/// links while staying well above BDP (64–128 KiB covers up to ~4 Mbps @ 250 ms RTT).
pub const RELAY_STREAM_WINDOW_BYTES: u32 = 128 * 1024;

pub const RELAY_STREAM_WINDOW_REFILL_THRESHOLD: u32 = 64 * 1024;

/// Multiplexed frame kind.
///
/// Kinds `0x01..=0x03` are control-channel frames sent on `stream == 0`.
/// Kinds `0x10..=0x13` are multiplexed data-stream frames sent on `stream > 0`
/// (serving streaming file, blob, and HTML render transfers and reserved for future PTY streams).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameType {
    ControlJson = 0x01,
    Ping = 0x02,
    Pong = 0x03,
    StreamData = 0x10,
    StreamWindowUpdate = 0x11,
    StreamClose = 0x12,
    StreamControl = 0x13,
}

impl FrameType {
    pub fn from_byte(byte: u8) -> Result<Self, RemoteCoreError> {
        match byte {
            0x01 => Ok(Self::ControlJson),
            0x02 => Ok(Self::Ping),
            0x03 => Ok(Self::Pong),
            0x10 => Ok(Self::StreamData),
            0x11 => Ok(Self::StreamWindowUpdate),
            0x12 => Ok(Self::StreamClose),
            0x13 => Ok(Self::StreamControl),
            _ => Err(RemoteCoreError::Malformed("unsupported frame kind")),
        }
    }

    pub const fn is_multiplexed_stream(self) -> bool {
        matches!(
            self,
            Self::StreamData | Self::StreamWindowUpdate | Self::StreamClose | Self::StreamControl
        )
    }

    pub const fn supports_compression(self) -> bool {
        matches!(self, Self::ControlJson | Self::StreamControl)
    }
}

/// Attempts raw deflate compression when `ty` benefits from compression and `payload` meets
/// [`COMPRESS_MIN_BYTES`]. Falls back to the uncompressed payload if compression does not shrink it.
pub fn maybe_compress_payload(ty: FrameType, payload: &[u8]) -> (bool, Cow<'_, [u8]>) {
    if !ty.supports_compression() || payload.len() < COMPRESS_MIN_BYTES {
        return (false, Cow::Borrowed(payload));
    }

    let mut encoder = DeflateEncoder::new(
        Vec::with_capacity(payload.len() / 2),
        Compression::new(DEFLATE_LEVEL),
    );

    if encoder.write_all(payload).is_err() {
        return (false, Cow::Borrowed(payload));
    }

    match encoder.finish() {
        Ok(compressed) if compressed.len() < payload.len() => (true, Cow::Owned(compressed)),
        _ => (false, Cow::Borrowed(payload)),
    }
}

/// Decompresses a raw deflate payload while enforcing a hard upper bound (`max_bytes`) to prevent
/// zip-bomb memory exhaustion.
pub fn decompress_payload_bounded(
    payload: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>, RemoteCoreError> {
    let mut decoder = DeflateDecoder::new(payload).take((max_bytes as u64).saturating_add(1));

    let mut out = Vec::with_capacity(
        payload
            .len()
            .saturating_mul(3)
            .min(max_bytes.min(256 * 1024)),
    );

    decoder
        .read_to_end(&mut out)
        .map_err(|_| RemoteCoreError::Malformed("invalid deflate frame payload"))?;

    if out.len() > max_bytes {
        return Err(RemoteCoreError::PayloadTooLarge {
            actual: out.len(),
            limit: max_bytes,
        });
    }

    Ok(out)
}

/// Encodes a 4-byte credit window increment for [`FrameType::StreamWindowUpdate`].
pub fn encode_stream_window_update(credit_bytes: u32) -> [u8; STREAM_WINDOW_UPDATE_LEN] {
    credit_bytes.to_le_bytes()
}

/// Decodes a 4-byte credit window increment from [`FrameType::StreamWindowUpdate`].
pub fn decode_stream_window_update(payload: &[u8]) -> Result<u32, RemoteCoreError> {
    let bytes: [u8; STREAM_WINDOW_UPDATE_LEN] = payload
        .try_into()
        .map_err(|_| RemoteCoreError::Malformed("invalid stream window update length"))?;
    let credit = u32::from_le_bytes(bytes);

    if credit == 0 {
        return Err(RemoteCoreError::Malformed(
            "stream window update credit must be non-zero",
        ));
    }

    Ok(credit)
}

/// Decoded payload for [`FrameType::StreamClose`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamClosePayload {
    pub code: u16,
    pub reason: String,
}

impl StreamClosePayload {
    pub fn ok() -> Self {
        Self {
            code: STREAM_CLOSE_OK,
            reason: String::new(),
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, RemoteCoreError> {
        let reason_bytes = self.reason.as_bytes();

        if reason_bytes.len() > STREAM_CLOSE_MAX_REASON_BYTES {
            return Err(RemoteCoreError::PayloadTooLarge {
                actual: reason_bytes.len(),
                limit: STREAM_CLOSE_MAX_REASON_BYTES,
            });
        }

        let mut out = Vec::with_capacity(2 + reason_bytes.len());
        out.extend_from_slice(&self.code.to_le_bytes());
        out.extend_from_slice(reason_bytes);

        Ok(out)
    }

    pub fn decode(payload: &[u8]) -> Result<Self, RemoteCoreError> {
        if payload.len() < 2 {
            return Err(RemoteCoreError::Malformed("stream close payload too short"));
        }

        let reason_bytes = &payload[2..];

        if reason_bytes.len() > STREAM_CLOSE_MAX_REASON_BYTES {
            return Err(RemoteCoreError::PayloadTooLarge {
                actual: reason_bytes.len(),
                limit: STREAM_CLOSE_MAX_REASON_BYTES,
            });
        }

        let code = u16::from_le_bytes([payload[0], payload[1]]);
        let reason = from_utf8(reason_bytes)
            .map_err(|_| RemoteCoreError::Malformed("stream close reason is not valid UTF-8"))?
            .to_string();

        Ok(Self { code, reason })
    }
}

/// Pure sans-I/O credit-based flow controller for one bidirectional multiplexed stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamFlowController {
    send_credit: u32,
    recv_window: u32,
    recv_remaining: u32,
    pending_recv_refill: u32,
    refill_threshold: u32,
}

impl Default for StreamFlowController {
    fn default() -> Self {
        Self::new(DEFAULT_STREAM_WINDOW_BYTES, STREAM_WINDOW_REFILL_THRESHOLD)
    }
}

impl StreamFlowController {
    pub fn new(initial_window_bytes: u32, refill_threshold: u32) -> Self {
        let window = initial_window_bytes.max(1);
        let threshold = refill_threshold.clamp(1, window);

        Self {
            send_credit: window,
            recv_window: window,
            recv_remaining: window,
            pending_recv_refill: 0,
            refill_threshold: threshold,
        }
    }

    pub const fn send_credit(&self) -> u32 {
        self.send_credit
    }

    pub const fn recv_remaining(&self) -> u32 {
        self.recv_remaining
    }

    /// Consumes up to `requested` bytes of outbound send credit, returning how many bytes may be
    /// transmitted right now (`0` when stalled awaiting a peer `StreamWindowUpdate`).
    pub fn take_send_budget(&mut self, requested: usize) -> usize {
        let grant = requested.min(self.send_credit as usize);
        self.send_credit -= grant as u32;
        grant
    }

    /// Applies an inbound `StreamWindowUpdate` credit grant from the remote peer.
    pub fn apply_remote_credit(&mut self, credit_bytes: u32) -> Result<u32, RemoteCoreError> {
        if credit_bytes == 0 {
            return Err(RemoteCoreError::Malformed(
                "stream window update credit must be non-zero",
            ));
        }

        self.send_credit =
            self.send_credit
                .checked_add(credit_bytes)
                .ok_or(RemoteCoreError::ReassemblyLimit(
                    "stream send credit overflow",
                ))?;

        Ok(self.send_credit)
    }

    /// Accounts for an inbound `StreamData` chunk against our advertised receive window.
    pub fn record_received(&mut self, byte_len: usize) -> Result<(), RemoteCoreError> {
        let len = u32::try_from(byte_len).map_err(|_| {
            RemoteCoreError::ReassemblyLimit("stream data chunk exceeds receive window")
        })?;

        if len > self.recv_remaining {
            return Err(RemoteCoreError::ReassemblyLimit(
                "peer exceeded stream receive window",
            ));
        }

        self.recv_remaining -= len;

        Ok(())
    }

    /// Marks `byte_len` received bytes as consumed by the application and returns a
    /// `StreamWindowUpdate` credit increment once accumulated freed space reaches `refill_threshold`.
    pub fn release_consumed(&mut self, byte_len: usize) -> Option<u32> {
        let len = u32::try_from(byte_len).unwrap_or(u32::MAX);
        let max_releasable = self
            .recv_window
            .saturating_sub(self.recv_remaining)
            .saturating_sub(self.pending_recv_refill);
        let accepted = len.min(max_releasable);
        self.pending_recv_refill = self.pending_recv_refill.saturating_add(accepted);

        if self.pending_recv_refill >= self.refill_threshold {
            let grant = self.pending_recv_refill;
            self.pending_recv_refill = 0;
            self.recv_remaining = self.recv_remaining.saturating_add(grant);
            Some(grant)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawFrame {
    pub stream: u32,
    pub ty: FrameType,
    pub flags: u8,
    pub payload: Vec<u8>,
}

/// Completed logical frame output from [`FrameReassembler`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReassembledFrame {
    pub stream: u32,
    pub ty: FrameType,
    pub compressed: bool,
    pub payload: Vec<u8>,
}

/// Splits a logical message into one or more framed buffers that each fit inside a Noise message.
pub fn encode_frames(
    stream: u32,
    ty: FrameType,
    payload: &[u8],
) -> Result<Vec<Vec<u8>>, RemoteCoreError> {
    encode_frames_with_flags(stream, ty, 0, payload)
}

/// Splits a logical message into one or more framed buffers with `extra_flags`
/// (e.g. [`FLAG_COMPRESSED`]) on every fragment.
pub fn encode_frames_with_flags(
    stream: u32,
    ty: FrameType,
    extra_flags: u8,
    payload: &[u8],
) -> Result<Vec<Vec<u8>>, RemoteCoreError> {
    if (extra_flags & !(FLAG_COMPRESSED)) != 0 {
        return Err(RemoteCoreError::Malformed("unsupported extra frame flags"));
    }
    if payload.len() > MAX_MESSAGE_BYTES {
        return Err(RemoteCoreError::PayloadTooLarge {
            actual: payload.len(),
            limit: MAX_MESSAGE_BYTES,
        });
    }
    if payload.is_empty() {
        return Ok(vec![encode_single_frame(stream, ty, extra_flags, &[])]);
    }

    let chunks: Vec<&[u8]> = payload.chunks(MAX_FRAME_PAYLOAD).collect();

    if chunks.len() > MAX_FRAGMENTS_PER_MESSAGE {
        return Err(RemoteCoreError::ReassemblyLimit("too many frame fragments"));
    }

    let last_index = chunks.len() - 1;
    let mut out = Vec::with_capacity(chunks.len());

    for (index, chunk) in chunks.into_iter().enumerate() {
        let flags = extra_flags | if index < last_index { FLAG_MORE } else { 0 };
        out.push(encode_single_frame(stream, ty, flags, chunk));
    }

    Ok(out)
}

fn encode_single_frame(stream: u32, ty: FrameType, flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    buf.extend_from_slice(&stream.to_le_bytes());
    buf.push(ty as u8);
    buf.push(flags);
    buf.extend_from_slice(payload);
    buf
}

pub fn decode_frame(raw: &[u8]) -> Result<RawFrame, RemoteCoreError> {
    if raw.len() < FRAME_HEADER_LEN {
        return Err(RemoteCoreError::Malformed(
            "frame shorter than 6-byte header",
        ));
    }

    let stream = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let ty = FrameType::from_byte(raw[4])?;
    let flags = raw[5];

    if (flags & !KNOWN_FLAGS_MASK) != 0 {
        return Err(RemoteCoreError::Malformed("unknown frame flags"));
    }

    let payload = raw[FRAME_HEADER_LEN..].to_vec();

    if payload.len() > MAX_FRAME_PAYLOAD {
        return Err(RemoteCoreError::PayloadTooLarge {
            actual: payload.len(),
            limit: MAX_FRAME_PAYLOAD,
        });
    }

    Ok(RawFrame {
        stream,
        ty,
        flags,
        payload,
    })
}

struct PartialMessage {
    ty: FrameType,
    compressed: bool,
    bytes: Vec<u8>,
    fragments: usize,
    started_at_ms: u64,
}

/// Reassembles fragmented multiplexed frames while enforcing strict memory and timeout bounds.
pub struct FrameReassembler {
    pending: HashMap<u32, PartialMessage>,
    total_pending_bytes: usize,
    #[cfg(not(target_arch = "wasm32"))]
    instant_origin: Option<Instant>,
}

impl Default for FrameReassembler {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameReassembler {
    pub fn new() -> Self {
        Self {
            pending: HashMap::new(),
            total_pending_bytes: 0,
            #[cfg(not(target_arch = "wasm32"))]
            instant_origin: None,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn push(
        &mut self,
        frame: RawFrame,
        now: Instant,
    ) -> Result<Option<ReassembledFrame>, RemoteCoreError> {
        let origin = *self.instant_origin.get_or_insert(now);
        let now_ms = now.saturating_duration_since(origin).as_millis() as u64;
        self.push_at_ms(frame, now_ms)
    }

    pub fn push_at_ms(
        &mut self,
        frame: RawFrame,
        now_ms: u64,
    ) -> Result<Option<ReassembledFrame>, RemoteCoreError> {
        self.evict_expired_at_ms(now_ms);
        let has_more = (frame.flags & FLAG_MORE) != 0;
        let compressed = (frame.flags & FLAG_COMPRESSED) != 0;

        if !has_more && !self.pending.contains_key(&frame.stream) {
            return Ok(Some(ReassembledFrame {
                stream: frame.stream,
                ty: frame.ty,
                compressed,
                payload: frame.payload,
            }));
        }

        if let Some(existing) = self.pending.get(&frame.stream) {
            if existing.ty != frame.ty {
                self.remove_stream(frame.stream);
                return Err(RemoteCoreError::Malformed(
                    "mismatched fragment kind on stream",
                ));
            }
            if existing.compressed != compressed {
                self.remove_stream(frame.stream);
                return Err(RemoteCoreError::Malformed(
                    "mismatched compression flag on stream",
                ));
            }
            if existing.fragments >= MAX_FRAGMENTS_PER_MESSAGE {
                self.remove_stream(frame.stream);
                return Err(RemoteCoreError::ReassemblyLimit("fragment count exceeded"));
            }

            let next_len = existing.bytes.len() + frame.payload.len();

            if next_len > MAX_MESSAGE_BYTES {
                self.remove_stream(frame.stream);
                return Err(RemoteCoreError::PayloadTooLarge {
                    actual: next_len,
                    limit: MAX_MESSAGE_BYTES,
                });
            }
        } else if self.pending.len() >= MAX_PENDING_STREAMS {
            return Err(RemoteCoreError::ReassemblyLimit(
                "pending stream cap exceeded",
            ));
        }

        if self.total_pending_bytes + frame.payload.len() > MAX_TOTAL_PENDING_BYTES {
            return Err(RemoteCoreError::ReassemblyLimit(
                "total pending bytes exceeded",
            ));
        }

        self.total_pending_bytes += frame.payload.len();

        let entry = self
            .pending
            .entry(frame.stream)
            .or_insert_with(|| PartialMessage {
                ty: frame.ty,
                compressed,
                bytes: Vec::with_capacity(frame.payload.len()),
                fragments: 0,
                started_at_ms: now_ms,
            });
        entry.bytes.extend_from_slice(&frame.payload);
        entry.fragments += 1;

        if has_more {
            return Ok(None);
        }

        let completed = self
            .pending
            .remove(&frame.stream)
            .ok_or(RemoteCoreError::Malformed("missing completed stream"))?;
        self.total_pending_bytes = self
            .total_pending_bytes
            .saturating_sub(completed.bytes.len());

        Ok(Some(ReassembledFrame {
            stream: frame.stream,
            ty: completed.ty,
            compressed: completed.compressed,
            payload: completed.bytes,
        }))
    }

    pub fn evict_expired_at_ms(&mut self, now_ms: u64) {
        let expired: Vec<u32> = self
            .pending
            .iter()
            .filter_map(|(&stream, partial)| {
                if now_ms.saturating_sub(partial.started_at_ms) >= PARTIAL_TIMEOUT_MS {
                    Some(stream)
                } else {
                    None
                }
            })
            .collect();

        for stream in expired {
            self.remove_stream(stream);
        }
    }

    fn remove_stream(&mut self, stream: u32) {
        if let Some(removed) = self.pending.remove(&stream) {
            self.total_pending_bytes = self.total_pending_bytes.saturating_sub(removed.bytes.len());
        }
    }
}

/// Cancel-safe incremental reader for `[u32-le length][payload]` framing over byte streams
/// (QUIC / WebTransport). Storing this state outside `tokio::select!` loops guarantees that
/// cancelling a read branch midway through a fragmented frame never loses bytes or corrupts framing.
#[derive(Clone, Debug, Default)]
pub struct LengthPrefixedFrameReader {
    len_buf: [u8; 4],
    len_pos: usize,
    payload: Vec<u8>,
    payload_pos: usize,
}

impl LengthPrefixedFrameReader {
    /// Returns the mutable destination slice for the next cancel-safe `read()` call.
    pub fn next_read_slice(&mut self) -> &mut [u8] {
        if self.len_pos < 4 {
            &mut self.len_buf[self.len_pos..]
        } else {
            &mut self.payload[self.payload_pos..]
        }
    }

    /// Returns `true` when no bytes of an incomplete frame are currently buffered.
    pub fn is_at_frame_boundary(&self) -> bool {
        self.len_pos == 0 && self.payload_pos == 0
    }

    /// Records `n` newly read bytes into the current frame buffer.
    ///
    /// Returns `Ok(Some(frame))` once a full frame is assembled, `Ok(None)` when more bytes are
    /// needed, or `Err(frame_len)` if the decoded length exceeds `max_frame_bytes`.
    pub fn advance(&mut self, n: usize, max_frame_bytes: usize) -> Result<Option<Vec<u8>>, usize> {
        if self.len_pos < 4 {
            self.len_pos += n;

            if self.len_pos == 4 {
                let len = u32::from_le_bytes(self.len_buf) as usize;

                if len > max_frame_bytes {
                    self.reset();
                    return Err(len);
                }

                if len == 0 {
                    self.reset();
                    return Ok(Some(Vec::new()));
                }

                self.payload = vec![0u8; len];
                self.payload_pos = 0;
            }

            Ok(None)
        } else {
            self.payload_pos += n;

            if self.payload_pos == self.payload.len() {
                let frame = mem::take(&mut self.payload);
                self.reset();
                Ok(Some(frame))
            } else {
                Ok(None)
            }
        }
    }

    pub fn reset(&mut self) {
        self.len_pos = 0;
        self.payload.clear();
        self.payload_pos = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_frame_roundtrip_and_interleaving() {
        let big = vec![0xab; MAX_FRAME_PAYLOAD * 2 + 123];
        let ping_frames = encode_frames(0, FrameType::Ping, &[]).unwrap();
        let big_frames =
            encode_frames_with_flags(0, FrameType::ControlJson, FLAG_COMPRESSED, &big).unwrap();
        assert_eq!(ping_frames.len(), 1);
        assert_eq!(big_frames.len(), 3);

        let now = Instant::now();
        let mut reassembler = FrameReassembler::new();
        let f0 = decode_frame(&big_frames[0]).unwrap();
        assert_eq!(reassembler.push(f0, now).unwrap(), None);
        let f1 = decode_frame(&big_frames[1]).unwrap();
        assert_eq!(reassembler.push(f1, now).unwrap(), None);
        let f2 = decode_frame(&big_frames[2]).unwrap();
        let completed = reassembler.push(f2, now).unwrap().unwrap();
        assert_eq!(completed.stream, 0);
        assert_eq!(completed.ty, FrameType::ControlJson);
        assert!(completed.compressed);
        assert_eq!(completed.payload, big);
    }

    #[test]
    fn deflate_compression_threshold_fallback_and_zip_bomb_guard() {
        // Below threshold: never compressed.
        let small = br#"{"kind":"event","type":"ping"}"#;
        let (used, out) = maybe_compress_payload(FrameType::ControlJson, small);
        assert!(!used);
        assert_eq!(out.as_ref(), small);

        // Large repetitive JSON compresses dramatically.
        let big_json = format!(
            r#"{{"items":[{}]}}"#,
            vec![r#"{"chatId":"c1","title":"Refactor protocol","status":"completed"}"#; 100]
                .join(",")
        );
        let (used, compressed) =
            maybe_compress_payload(FrameType::ControlJson, big_json.as_bytes());
        assert!(used);
        assert!(compressed.len() < big_json.len() / 4);
        let restored = decompress_payload_bounded(&compressed, MAX_MESSAGE_BYTES).unwrap();
        assert_eq!(restored, big_json.as_bytes());

        // Zip bomb guard rejects payloads expanding past max_bytes.
        let err = decompress_payload_bounded(&compressed, 128).unwrap_err();
        assert!(matches!(err, RemoteCoreError::PayloadTooLarge { .. }));

        // StreamData is never compressed.
        let (used_stream, _) = maybe_compress_payload(FrameType::StreamData, big_json.as_bytes());
        assert!(!used_stream);
    }

    #[test]
    fn fragmented_mismatched_compression_flag_rejected() {
        let big = vec![0x42; MAX_FRAME_PAYLOAD + 100];
        let frames =
            encode_frames_with_flags(0, FrameType::ControlJson, FLAG_COMPRESSED, &big).unwrap();
        assert_eq!(frames.len(), 2);

        let now = Instant::now();
        let mut reassembler = FrameReassembler::new();
        let f0 = decode_frame(&frames[0]).unwrap();
        assert_eq!(reassembler.push(f0, now).unwrap(), None);

        let mut f1 = decode_frame(&frames[1]).unwrap();
        f1.flags &= !FLAG_COMPRESSED;
        assert!(matches!(
            reassembler.push(f1, now),
            Err(RemoteCoreError::Malformed(_))
        ));
    }

    #[test]
    fn stream_flow_controller_enforces_window_and_refills() {
        let mut fc = StreamFlowController::new(100, 40);
        assert_eq!(fc.take_send_budget(60), 60);
        assert_eq!(fc.take_send_budget(60), 40);
        assert_eq!(fc.take_send_budget(10), 0);

        assert_eq!(fc.apply_remote_credit(50).unwrap(), 50);
        assert_eq!(fc.take_send_budget(30), 30);

        fc.record_received(60).unwrap();
        assert_eq!(fc.recv_remaining(), 40);
        assert!(fc.record_received(50).is_err());

        // Consuming below threshold buffers refill; crossing threshold emits refill credit.
        assert_eq!(fc.release_consumed(20), None);
        assert_eq!(fc.release_consumed(25), Some(45));
        assert_eq!(fc.recv_remaining(), 85);
    }

    #[test]
    fn stream_window_and_close_payload_roundtrip() {
        let encoded = encode_stream_window_update(65_536);
        assert_eq!(decode_stream_window_update(&encoded).unwrap(), 65_536);
        assert!(decode_stream_window_update(&encode_stream_window_update(0)).is_err());

        let close = StreamClosePayload {
            code: STREAM_CLOSE_CANCELLED,
            reason: "user cancelled".to_string(),
        };
        let raw = close.encode().unwrap();
        assert_eq!(StreamClosePayload::decode(&raw).unwrap(), close);
    }

    #[test]
    fn length_prefixed_frame_reader_handles_arbitrary_splits_and_bounds() {
        let mut reader = LengthPrefixedFrameReader::default();
        assert!(reader.is_at_frame_boundary());

        let msg1 = b"hello world";
        let msg2 = b"quic";
        let mut encoded = Vec::new();
        encoded.extend_from_slice(&(msg1.len() as u32).to_le_bytes());
        encoded.extend_from_slice(msg1);
        encoded.extend_from_slice(&(msg2.len() as u32).to_le_bytes());
        encoded.extend_from_slice(msg2);

        // Feed 1 byte at a time to simulate worst-case fragmentation / select! preemption.
        let mut decoded = Vec::new();

        for &byte in &encoded {
            let slice = reader.next_read_slice();
            slice[0] = byte;
            if let Some(frame) = reader.advance(1, 1024).unwrap() {
                decoded.push(frame);
            }
        }

        assert!(reader.is_at_frame_boundary());
        assert_eq!(decoded, vec![msg1.to_vec(), msg2.to_vec()]);

        // Oversized header returns Err(len) and resets state.
        let oversize = (2048u32).to_le_bytes();
        let slice = reader.next_read_slice();
        slice.copy_from_slice(&oversize);
        assert_eq!(reader.advance(4, 1024), Err(2048));
        assert!(reader.is_at_frame_boundary());
    }
}
