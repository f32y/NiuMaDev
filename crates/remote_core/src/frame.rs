use std::collections::HashMap;
use std::str::from_utf8;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

use crate::error::RemoteCoreError;
use crate::noise::MAX_NOISE_PLAINTEXT;

pub const FRAME_HEADER_LEN: usize = 6;
pub const FLAG_MORE: u8 = 0x01;
pub const MAX_FRAME_PAYLOAD: usize = MAX_NOISE_PLAINTEXT - FRAME_HEADER_LEN;
pub const MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_TOTAL_PENDING_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_PENDING_STREAMS: usize = 16;
pub const MAX_FRAGMENTS_PER_MESSAGE: usize = 1024;
pub const PARTIAL_TIMEOUT_MS: u64 = 60_000;

pub const BINARY_CHUNK_HEADER_LEN: usize = 24;
pub const MAX_BINARY_TRANSFER_BYTES: usize = 16 * 1024 * 1024;
pub const BINARY_CHUNK_DATA_CAP: usize = MAX_FRAME_PAYLOAD - BINARY_CHUNK_HEADER_LEN;

pub const STREAM_WINDOW_UPDATE_LEN: usize = 4;
pub const STREAM_CLOSE_MAX_REASON_BYTES: usize = 4096;
pub const STREAM_CLOSE_OK: u16 = 0;
pub const STREAM_CLOSE_CANCELLED: u16 = 1;
pub const STREAM_CLOSE_ERROR: u16 = 2;
pub const DEFAULT_STREAM_WINDOW_BYTES: u32 = 1024 * 1024;
pub const STREAM_WINDOW_REFILL_THRESHOLD: u32 = 256 * 1024;

/// Multiplexed frame kind.
///
/// Kinds `0x01..=0x04` are control-channel frames sent on `stream == 0`.
/// Kinds `0x10..=0x13` are multiplexed data-stream frames sent on `stream > 0`
/// (serving streaming file transfers today and reserved for future interactive PTY streams).
/// Kinds `0x14..=0x15` remain reserved for future stream extensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameType {
    ControlJson = 0x01,
    Ping = 0x02,
    Pong = 0x03,
    BinaryChunk = 0x04,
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
            0x04 => Ok(Self::BinaryChunk),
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

/// Splits a logical message into one or more framed buffers that each fit inside a Noise message.
pub fn encode_frames(
    stream: u32,
    ty: FrameType,
    payload: &[u8],
) -> Result<Vec<Vec<u8>>, RemoteCoreError> {
    if payload.len() > MAX_MESSAGE_BYTES {
        return Err(RemoteCoreError::PayloadTooLarge {
            actual: payload.len(),
            limit: MAX_MESSAGE_BYTES,
        });
    }
    if payload.is_empty() {
        return Ok(vec![encode_single_frame(stream, ty, 0, &[])]);
    }

    let chunks: Vec<&[u8]> = payload.chunks(MAX_FRAME_PAYLOAD).collect();

    if chunks.len() > MAX_FRAGMENTS_PER_MESSAGE {
        return Err(RemoteCoreError::ReassemblyLimit("too many frame fragments"));
    }

    let last_index = chunks.len() - 1;
    let mut out = Vec::with_capacity(chunks.len());

    for (index, chunk) in chunks.into_iter().enumerate() {
        let flags = if index < last_index { FLAG_MORE } else { 0 };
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

    if (flags & !FLAG_MORE) != 0 {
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
    ) -> Result<Option<(u32, FrameType, Vec<u8>)>, RemoteCoreError> {
        let origin = *self.instant_origin.get_or_insert(now);
        let now_ms = now.saturating_duration_since(origin).as_millis() as u64;
        self.push_at_ms(frame, now_ms)
    }

    pub fn push_at_ms(
        &mut self,
        frame: RawFrame,
        now_ms: u64,
    ) -> Result<Option<(u32, FrameType, Vec<u8>)>, RemoteCoreError> {
        self.evict_expired_at_ms(now_ms);
        let has_more = (frame.flags & FLAG_MORE) != 0;

        if !has_more && !self.pending.contains_key(&frame.stream) {
            return Ok(Some((frame.stream, frame.ty, frame.payload)));
        }

        if let Some(existing) = self.pending.get(&frame.stream) {
            if existing.ty != frame.ty {
                self.remove_stream(frame.stream);
                return Err(RemoteCoreError::Malformed(
                    "mismatched fragment kind on stream",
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

        Ok(Some((frame.stream, completed.ty, completed.bytes)))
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

/// 24-byte binary transfer chunk header placed at the start of `FrameType::BinaryChunk` payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BinaryChunkHeader {
    pub transfer_id: u64,
    pub offset: u64,
    pub total: u64,
}

/// Encodes a binary payload into sequential `BinaryChunk` frame payloads.
pub fn encode_binary_chunks(
    transfer_id: u64,
    data: &[u8],
) -> Result<Vec<Vec<u8>>, RemoteCoreError> {
    if data.len() > MAX_BINARY_TRANSFER_BYTES {
        return Err(RemoteCoreError::PayloadTooLarge {
            actual: data.len(),
            limit: MAX_BINARY_TRANSFER_BYTES,
        });
    }

    let total = data.len() as u64;

    if data.is_empty() {
        return Ok(vec![encode_binary_chunk_payload(
            BinaryChunkHeader {
                transfer_id,
                offset: 0,
                total: 0,
            },
            &[],
        )]);
    }

    let mut out = Vec::new();
    let mut offset: usize = 0;

    while offset < data.len() {
        let end = (offset + BINARY_CHUNK_DATA_CAP).min(data.len());

        let header = BinaryChunkHeader {
            transfer_id,
            offset: offset as u64,
            total,
        };
        out.push(encode_binary_chunk_payload(header, &data[offset..end]));
        offset = end;
    }

    Ok(out)
}

fn encode_binary_chunk_payload(header: BinaryChunkHeader, data: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(BINARY_CHUNK_HEADER_LEN + data.len());
    buf.extend_from_slice(&header.transfer_id.to_le_bytes());
    buf.extend_from_slice(&header.offset.to_le_bytes());
    buf.extend_from_slice(&header.total.to_le_bytes());
    buf.extend_from_slice(data);
    buf
}

pub fn decode_binary_chunk(payload: &[u8]) -> Result<(BinaryChunkHeader, &[u8]), RemoteCoreError> {
    if payload.len() < BINARY_CHUNK_HEADER_LEN {
        return Err(RemoteCoreError::Malformed(
            "binary chunk shorter than 24-byte header",
        ));
    }

    let transfer_id = u64::from_le_bytes(
        payload[0..8]
            .try_into()
            .map_err(|_| RemoteCoreError::Malformed("transfer_id bytes"))?,
    );

    let offset = u64::from_le_bytes(
        payload[8..16]
            .try_into()
            .map_err(|_| RemoteCoreError::Malformed("offset bytes"))?,
    );

    let total = u64::from_le_bytes(
        payload[16..24]
            .try_into()
            .map_err(|_| RemoteCoreError::Malformed("total bytes"))?,
    );

    if total > MAX_BINARY_TRANSFER_BYTES as u64 {
        return Err(RemoteCoreError::PayloadTooLarge {
            actual: total as usize,
            limit: MAX_BINARY_TRANSFER_BYTES,
        });
    }

    let data = &payload[BINARY_CHUNK_HEADER_LEN..];

    if offset.saturating_add(data.len() as u64) > total {
        return Err(RemoteCoreError::Malformed(
            "binary chunk exceeds declared total",
        ));
    }

    Ok((
        BinaryChunkHeader {
            transfer_id,
            offset,
            total,
        },
        data,
    ))
}

struct PendingBinaryTransfer {
    total: usize,
    bytes: Vec<u8>,
    started_at_ms: u64,
}

/// Reassembles sequential `BinaryChunk` transfers by `transfer_id`.
pub struct BinaryTransferAssembler {
    pending: HashMap<u64, PendingBinaryTransfer>,
    total_pending_bytes: usize,
    #[cfg(not(target_arch = "wasm32"))]
    instant_origin: Option<Instant>,
}

impl Default for BinaryTransferAssembler {
    fn default() -> Self {
        Self::new()
    }
}

impl BinaryTransferAssembler {
    pub fn new() -> Self {
        Self {
            pending: HashMap::new(),
            total_pending_bytes: 0,
            #[cfg(not(target_arch = "wasm32"))]
            instant_origin: None,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn push_chunk(
        &mut self,
        payload: &[u8],
        now: Instant,
    ) -> Result<Option<(u64, Vec<u8>)>, RemoteCoreError> {
        let origin = *self.instant_origin.get_or_insert(now);
        let now_ms = now.saturating_duration_since(origin).as_millis() as u64;
        self.push_chunk_at_ms(payload, now_ms)
    }

    pub fn push_chunk_at_ms(
        &mut self,
        payload: &[u8],
        now_ms: u64,
    ) -> Result<Option<(u64, Vec<u8>)>, RemoteCoreError> {
        self.evict_expired_at_ms(now_ms);
        let (header, data) = decode_binary_chunk(payload)?;
        let total = header.total as usize;
        let offset = header.offset as usize;

        if total == 0 && offset == 0 && data.is_empty() {
            return Ok(Some((header.transfer_id, Vec::new())));
        }

        if let Some(existing) = self.pending.get(&header.transfer_id) {
            if existing.total != total {
                self.remove_transfer(header.transfer_id);
                return Err(RemoteCoreError::Malformed("binary transfer total changed"));
            }
            if existing.bytes.len() != offset {
                self.remove_transfer(header.transfer_id);
                return Err(RemoteCoreError::Malformed(
                    "out-of-order binary chunk offset",
                ));
            }
        } else {
            if offset != 0 {
                return Err(RemoteCoreError::Malformed(
                    "binary transfer must start at offset 0",
                ));
            }
            if self.pending.len() >= MAX_PENDING_STREAMS {
                return Err(RemoteCoreError::ReassemblyLimit(
                    "too many pending binary transfers",
                ));
            }
        }

        if self.total_pending_bytes + data.len() > MAX_TOTAL_PENDING_BYTES {
            return Err(RemoteCoreError::ReassemblyLimit(
                "pending binary bytes exceeded",
            ));
        }

        self.total_pending_bytes += data.len();

        let entry =
            self.pending
                .entry(header.transfer_id)
                .or_insert_with(|| PendingBinaryTransfer {
                    total,
                    bytes: Vec::with_capacity(total.min(256 * 1024)),
                    started_at_ms: now_ms,
                });
        entry.bytes.extend_from_slice(data);

        if entry.bytes.len() < entry.total {
            return Ok(None);
        }

        let completed =
            self.pending
                .remove(&header.transfer_id)
                .ok_or(RemoteCoreError::Malformed(
                    "missing completed binary transfer",
                ))?;

        self.total_pending_bytes = self
            .total_pending_bytes
            .saturating_sub(completed.bytes.len());

        Ok(Some((header.transfer_id, completed.bytes)))
    }

    pub fn evict_expired_at_ms(&mut self, now_ms: u64) {
        let expired: Vec<u64> = self
            .pending
            .iter()
            .filter_map(|(&id, pending)| {
                if now_ms.saturating_sub(pending.started_at_ms) >= PARTIAL_TIMEOUT_MS {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();

        for id in expired {
            self.remove_transfer(id);
        }
    }

    fn remove_transfer(&mut self, id: u64) {
        if let Some(removed) = self.pending.remove(&id) {
            self.total_pending_bytes = self.total_pending_bytes.saturating_sub(removed.bytes.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_frame_roundtrip_and_interleaving() {
        let big = vec![0xab; MAX_FRAME_PAYLOAD * 2 + 123];
        let ping_frames = encode_frames(0, FrameType::Ping, &[]).unwrap();
        let big_frames = encode_frames(0, FrameType::ControlJson, &big).unwrap();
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
        assert_eq!(completed.0, 0);
        assert_eq!(completed.1, FrameType::ControlJson);
        assert_eq!(completed.2, big);
    }

    #[test]
    fn binary_chunk_roundtrip() {
        let payload = vec![0x7f; BINARY_CHUNK_DATA_CAP + 4096];
        let chunks = encode_binary_chunks(77, &payload).unwrap();
        assert_eq!(chunks.len(), 2);
        let now = Instant::now();
        let mut assembler = BinaryTransferAssembler::new();
        assert_eq!(assembler.push_chunk(&chunks[0], now).unwrap(), None);
        let done = assembler.push_chunk(&chunks[1], now).unwrap().unwrap();
        assert_eq!(done.0, 77);
        assert_eq!(done.1, payload);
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
}
