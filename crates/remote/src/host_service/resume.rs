//! Short-disconnect session resume registry and bounded outbound event ring buffer.
//!
//! When an authenticated remote client disconnects transiently, the host keeps its event
//! subscriptions alive for up to 45 seconds and buffers outbound `RemoteEvent` frames (capped at
//! 256 events / 512 KiB). If the client reconnects with a matching `(sessionId, lastAckedSeq)`
//! within the buffer window, the host replays missed events and skips full `HostReady`/`ChatAttach`.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use nmd_remote_core::protocol::{RemoteControlMessage, RemoteEvent};
use parking_lot::Mutex;

use crate::host_service::rpc::RpcSessionState;
use crate::ws_channel::EncryptedChannel;

pub(crate) const SESSION_RESUME_TTL: Duration = Duration::from_secs(45);
const MAX_BUFFERED_EVENTS: usize = 256;
const MAX_BUFFERED_BYTES: usize = 512 * 1024;

struct BufferedEvent {
    seq: u64,
    encoded: Arc<[u8]>,
}

struct SessionSinkState {
    channel: Option<EncryptedChannel>,
    next_seq: u64,
    buffer: VecDeque<BufferedEvent>,
    buffered_bytes: usize,
    closed: bool,
}

/// Per-session outbound event sink that assigns monotonic sequence numbers, maintains a bounded
/// replay buffer, and seamlessly rebinds to a new [`EncryptedChannel`] on session resume.
pub(crate) struct SessionEventSink {
    state: Mutex<SessionSinkState>,
}

impl SessionEventSink {
    pub(crate) fn new(channel: EncryptedChannel) -> Self {
        Self {
            state: Mutex::new(SessionSinkState {
                channel: Some(channel),
                next_seq: 1,
                buffer: VecDeque::new(),
                buffered_bytes: 0,
                closed: false,
            }),
        }
    }

    /// Assigns the next sequence number, appends the encoded event to the replay ring buffer,
    /// and sends it over the active channel if currently attached.
    ///
    /// Returns `true` while the session is live or parked (buffering for resume), and `false`
    /// once the session has been permanently closed.
    pub(crate) fn emit_event(&self, event: RemoteEvent) -> bool {
        let mut guard = self.state.lock();

        if guard.closed {
            return false;
        }

        let seq = guard.next_seq;
        guard.next_seq = guard.next_seq.saturating_add(1);

        let message = RemoteControlMessage::Event {
            seq: Some(seq),
            event: Box::new(event),
        };

        let Ok(raw) = serde_json::to_vec(&message) else {
            return true;
        };

        let encoded: Arc<[u8]> = Arc::from(raw);
        let entry_bytes = encoded.len();

        guard.buffered_bytes = guard.buffered_bytes.saturating_add(entry_bytes);
        guard.buffer.push_back(BufferedEvent {
            seq,
            encoded: Arc::clone(&encoded),
        });

        while guard.buffer.len() > MAX_BUFFERED_EVENTS
            || (guard.buffered_bytes > MAX_BUFFERED_BYTES && guard.buffer.len() > 1)
        {
            if let Some(evicted) = guard.buffer.pop_front() {
                guard.buffered_bytes = guard.buffered_bytes.saturating_sub(evicted.encoded.len());
            } else {
                break;
            }
        }

        if let Some(channel) = guard.channel.as_ref() {
            let _ = channel.send_control_preencoded(encoded);
        }

        true
    }

    /// Detaches the underlying socket when a client disconnects so subscriptions keep buffering.
    pub(crate) fn detach_channel(&self) {
        self.state.lock().channel = None;
    }

    /// Permanently closes the sink, releasing buffered memory and stopping all attached forwarders.
    pub(crate) fn close(&self) {
        let mut guard = self.state.lock();
        guard.channel = None;
        guard.closed = true;
        guard.buffer.clear();
        guard.buffered_bytes = 0;
    }

    /// Returns `true` when the replay buffer still covers every event strictly after `last_acked_seq`.
    pub(crate) fn can_resume(&self, last_acked_seq: u64) -> bool {
        self.state.lock().covers(last_acked_seq)
    }

    /// Rebinds `new_channel` and replays every buffered event with `seq > last_acked_seq`.
    pub(crate) fn resume_attach(
        &self,
        last_acked_seq: u64,
        new_channel: EncryptedChannel,
    ) -> Result<usize, ()> {
        let mut guard = self.state.lock();

        if !guard.covers(last_acked_seq) {
            return Err(());
        }

        let mut replayed = 0usize;

        for entry in &guard.buffer {
            if entry.seq > last_acked_seq {
                if new_channel
                    .send_control_preencoded(Arc::clone(&entry.encoded))
                    .is_err()
                {
                    return Err(());
                }

                replayed += 1;
            }
        }

        guard.channel = Some(new_channel);

        Ok(replayed)
    }
}

impl SessionSinkState {
    fn covers(&self, last_acked_seq: u64) -> bool {
        if self.closed {
            return false;
        }

        let latest_seq = self.next_seq.saturating_sub(1);

        if last_acked_seq > latest_seq {
            return false;
        }

        if last_acked_seq == latest_seq {
            return true;
        }

        self.buffer
            .front()
            .is_some_and(|first| first.seq <= last_acked_seq.saturating_add(1))
    }
}

/// Temporarily parked host session awaiting reconnect within [`SESSION_RESUME_TTL`].
pub(crate) struct ParkedSession {
    pub(crate) session_id: String,
    pub(crate) sink: Arc<SessionEventSink>,
    pub(crate) rpc_session: RpcSessionState,
    pub(crate) park_token: u64,
}

impl ParkedSession {
    pub(crate) fn shutdown(self) {
        self.sink.close();
        self.rpc_session.abort_all();
    }
}

pub(crate) fn generate_session_id() -> String {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).expect("OS randomness available");
    hex::encode(bytes)
}
