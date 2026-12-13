use std::collections::VecDeque;
use std::mem;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::error::RuntimeError;

/// Maximum single NDJSON line size (80 MiB), sized above five 10 MiB Base64 image attachments (~67 MiB).
pub const MAX_STDIO_FRAME_BYTES: usize = 80 * 1024 * 1024;

pub const DEFAULT_WRITE_QUEUE_CAPACITY: usize = 256;
pub const DEFAULT_READ_CHANNEL_CAPACITY: usize = 256;
const READ_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct StdioTransportConfig {
    pub max_frame_bytes: usize,
    pub max_write_queue_items: usize,
    pub read_channel_capacity: usize,
}

impl Default for StdioTransportConfig {
    fn default() -> Self {
        Self {
            max_frame_bytes: MAX_STDIO_FRAME_BYTES,
            max_write_queue_items: DEFAULT_WRITE_QUEUE_CAPACITY,
            read_channel_capacity: DEFAULT_READ_CHANNEL_CAPACITY,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StdioIncoming {
    Line(String),
    OversizedFrame { dropped_bytes: usize },
    Closed { error: Option<String> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteCancelOutcome {
    RemovedFromQueue,
    AlreadyInFlightOrDone,
}

/// Handle allowing a caller to cancel a queued write before it leaves the FIFO queue,
/// or detect that cancellation arrived after the frame already started writing.
#[derive(Clone)]
pub struct WriteCancelToken {
    id: u64,
    cancelled: Arc<AtomicBool>,
    queue: Arc<Mutex<WriteQueueState>>,
}

impl WriteCancelToken {
    pub fn cancel(&self) -> WriteCancelOutcome {
        self.cancelled.store(true, Ordering::SeqCst);

        let removed = {
            let mut guard = self.queue.lock();

            guard
                .entries
                .iter()
                .position(|entry| entry.id == self.id)
                .and_then(|pos| guard.entries.remove(pos))
        };

        if let Some(removed) = removed {
            let _ = removed.ack_tx.send(Err(RuntimeError::invalid_request(
                "Queued write was cancelled before transmission",
            )));

            return WriteCancelOutcome::RemovedFromQueue;
        }

        WriteCancelOutcome::AlreadyInFlightOrDone
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

pub struct EnqueuedWrite {
    pub cancel_token: WriteCancelToken,
    pub completion: oneshot::Receiver<Result<(), RuntimeError>>,
}

struct QueuedWriteEntry {
    id: u64,
    payload: Vec<u8>,
    cancelled: Arc<AtomicBool>,
    ack_tx: oneshot::Sender<Result<(), RuntimeError>>,
}

struct WriteQueueState {
    entries: VecDeque<QueuedWriteEntry>,
    closed: bool,
    close_reason: Option<String>,
}

/// Reusable NDJSON stdio transport supporting up to 80 MiB frames, OS pipe backpressure,
/// isolated per-call payload validation, and a bounded cancellable FIFO write queue.
pub struct StdioLineTransport {
    config: StdioTransportConfig,
    next_write_id: AtomicU64,
    queue: Arc<Mutex<WriteQueueState>>,
    notify: Arc<Notify>,
    reader_task: Mutex<Option<JoinHandle<()>>>,
    writer_task: Mutex<Option<JoinHandle<()>>>,
}

impl StdioLineTransport {
    pub fn start<R, W>(
        incoming: R,
        outgoing: W,
        config: StdioTransportConfig,
    ) -> (Arc<Self>, mpsc::Receiver<StdioIncoming>)
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let queue = Arc::new(Mutex::new(WriteQueueState {
            entries: VecDeque::new(),
            closed: false,
            close_reason: None,
        }));

        let notify = Arc::new(Notify::new());

        let (incoming_tx, incoming_rx) =
            mpsc::channel::<StdioIncoming>(config.read_channel_capacity.max(1));

        let reader_task = spawn_line_reader(incoming, incoming_tx, config.max_frame_bytes);
        let writer_task = spawn_line_writer(outgoing, Arc::clone(&queue), Arc::clone(&notify));

        let transport = Arc::new(Self {
            config,
            next_write_id: AtomicU64::new(1),
            queue,
            notify,
            reader_task: Mutex::new(Some(reader_task)),
            writer_task: Mutex::new(Some(writer_task)),
        });

        (transport, incoming_rx)
    }

    pub fn config(&self) -> StdioTransportConfig {
        self.config
    }

    /// Enqueues a single newline-delimited frame without tearing down the transport when
    /// this caller overflows the frame limit or write queue cap.
    pub fn enqueue_line(&self, line: &str) -> Result<EnqueuedWrite, RuntimeError> {
        let raw_bytes = line.as_bytes();

        if raw_bytes.contains(&b'\n') || raw_bytes.contains(&b'\r') {
            return Err(RuntimeError::invalid_request(
                "NDJSON line payload cannot contain embedded newlines",
            ));
        }

        if raw_bytes.len() > self.config.max_frame_bytes {
            return Err(RuntimeError::invalid_request(format!(
                "Outbound frame size {} bytes exceeds {} byte limit",
                raw_bytes.len(),
                self.config.max_frame_bytes
            )));
        }

        let mut payload = Vec::with_capacity(raw_bytes.len() + 1);

        payload.extend_from_slice(raw_bytes);
        payload.push(b'\n');

        let id = self.next_write_id.fetch_add(1, Ordering::Relaxed);
        let cancelled = Arc::new(AtomicBool::new(false));
        let (ack_tx, completion) = oneshot::channel();

        {
            let mut guard = self.queue.lock();

            if guard.closed {
                let reason = guard
                    .close_reason
                    .clone()
                    .unwrap_or_else(|| "Stdio transport is closed".to_string());

                return Err(RuntimeError::not_ready(reason));
            }

            if guard.entries.len() >= self.config.max_write_queue_items {
                return Err(RuntimeError::busy("Stdio write queue is full"));
            }

            guard.entries.push_back(QueuedWriteEntry {
                id,
                payload,
                cancelled: Arc::clone(&cancelled),
                ack_tx,
            });
        }

        self.notify.notify_one();

        let cancel_token = WriteCancelToken {
            id,
            cancelled,
            queue: Arc::clone(&self.queue),
        };

        Ok(EnqueuedWrite {
            cancel_token,
            completion,
        })
    }

    /// Convenience helper that enqueues a line and awaits transmission completion.
    pub async fn write_line(&self, line: &str) -> Result<(), RuntimeError> {
        let ticket = self.enqueue_line(line)?;

        ticket
            .completion
            .await
            .map_err(|_| RuntimeError::not_ready("Stdio writer terminated before flush"))?
    }

    pub async fn close(&self) {
        let drained = {
            let mut guard = self.queue.lock();

            guard.closed = true;

            if guard.close_reason.is_none() {
                guard.close_reason = Some("Stdio transport closed".to_string());
            }

            std::mem::take(&mut guard.entries)
        };

        for entry in drained {
            let _ = entry
                .ack_tx
                .send(Err(RuntimeError::not_ready("Stdio transport closed")));
        }

        // Store a wakeup permit so the single writer task cannot miss shutdown if it
        // released `queue` before registering `notified()`.
        self.notify.notify_one();

        let writer = self.writer_task.lock().take();

        if let Some(handle) = writer {
            let _ = handle.await;
        }

        let reader = self.reader_task.lock().take();

        if let Some(handle) = reader {
            handle.abort();
        }
    }
}

impl Drop for StdioLineTransport {
    fn drop(&mut self) {
        let drained = {
            let mut guard = self.queue.lock();

            guard.closed = true;

            if guard.close_reason.is_none() {
                guard.close_reason = Some("Stdio transport dropped".to_string());
            }

            std::mem::take(&mut guard.entries)
        };

        for entry in drained {
            let _ = entry
                .ack_tx
                .send(Err(RuntimeError::not_ready("Stdio transport dropped")));
        }

        self.notify.notify_one();

        if let Some(handle) = self.writer_task.get_mut().take() {
            handle.abort();
        }

        if let Some(handle) = self.reader_task.get_mut().take() {
            handle.abort();
        }
    }
}

fn spawn_line_writer<W>(
    mut outgoing: W,
    queue: Arc<Mutex<WriteQueueState>>,
    notify: Arc<Notify>,
) -> JoinHandle<()>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            let next_entry = {
                let mut guard = queue.lock();

                let popped = guard.entries.pop_front();

                if popped.is_none() && guard.closed {
                    break;
                }

                popped
            };

            let Some(entry) = next_entry else {
                notify.notified().await;

                continue;
            };

            if entry.cancelled.load(Ordering::SeqCst) {
                let _ = entry.ack_tx.send(Err(RuntimeError::invalid_request(
                    "Queued write was cancelled before transmission",
                )));

                continue;
            }

            let write_res = match outgoing.write_all(&entry.payload).await {
                Ok(()) => outgoing.flush().await,
                Err(error) => Err(error),
            };

            match write_res {
                Ok(()) => {
                    let _ = entry.ack_tx.send(Ok(()));
                }
                Err(error) => {
                    let reason = format!("Stdio write failed: {error}");
                    let _ = entry.ack_tx.send(Err(RuntimeError::Io(error)));

                    let drained = {
                        let mut guard = queue.lock();

                        guard.closed = true;
                        guard.close_reason = Some(reason.clone());

                        std::mem::take(&mut guard.entries)
                    };

                    for pending in drained {
                        let _ = pending.ack_tx.send(Err(RuntimeError::not_ready(&reason)));
                    }

                    break;
                }
            }
        }

        let _ = outgoing.shutdown().await;
    })
}

fn spawn_line_reader<R>(
    mut incoming: R,
    tx: mpsc::Sender<StdioIncoming>,
    max_frame_bytes: usize,
) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut chunk = vec![0u8; READ_CHUNK_BYTES];
        let mut line_buf: Vec<u8> = Vec::with_capacity(4096);
        let mut dropping_oversized = false;
        let mut dropped_bytes = 0usize;

        loop {
            let read_len = match incoming.read(&mut chunk).await {
                Ok(0) => {
                    if dropping_oversized {
                        let _ = tx
                            .send(StdioIncoming::OversizedFrame { dropped_bytes })
                            .await;
                    } else if !line_buf.is_empty() {
                        let line = decode_line_bytes(&mut line_buf);

                        let _ = tx.send(StdioIncoming::Line(line)).await;
                    }

                    let _ = tx.send(StdioIncoming::Closed { error: None }).await;

                    break;
                }
                Ok(n) => n,
                Err(error) => {
                    let _ = tx
                        .send(StdioIncoming::Closed {
                            error: Some(error.to_string()),
                        })
                        .await;

                    break;
                }
            };

            let mut slice = &chunk[..read_len];

            while !slice.is_empty() {
                if dropping_oversized {
                    if let Some(newline_pos) = slice.iter().position(|&b| b == b'\n') {
                        dropped_bytes = dropped_bytes.saturating_add(newline_pos);
                        slice = &slice[newline_pos + 1..];
                        dropping_oversized = false;

                        let count = dropped_bytes;

                        dropped_bytes = 0;

                        if tx
                            .send(StdioIncoming::OversizedFrame {
                                dropped_bytes: count,
                            })
                            .await
                            .is_err()
                        {
                            return;
                        }
                    } else {
                        dropped_bytes = dropped_bytes.saturating_add(slice.len());
                        slice = &[];
                    }

                    continue;
                }

                if let Some(newline_pos) = slice.iter().position(|&b| b == b'\n') {
                    let part = &slice[..newline_pos];
                    let total_len = line_buf.len().saturating_add(part.len());

                    slice = &slice[newline_pos + 1..];

                    if total_len > max_frame_bytes {
                        line_buf.clear();

                        if tx
                            .send(StdioIncoming::OversizedFrame {
                                dropped_bytes: total_len,
                            })
                            .await
                            .is_err()
                        {
                            return;
                        }
                    } else {
                        line_buf.extend_from_slice(part);

                        let line = decode_line_bytes(&mut line_buf);

                        if tx.send(StdioIncoming::Line(line)).await.is_err() {
                            return;
                        }
                    }
                } else {
                    let total_len = line_buf.len().saturating_add(slice.len());

                    if total_len > max_frame_bytes {
                        dropped_bytes = total_len;

                        line_buf.clear();

                        dropping_oversized = true;
                    } else {
                        line_buf.extend_from_slice(slice);
                    }

                    slice = &[];
                }
            }
        }
    })
}

fn decode_line_bytes(line_buf: &mut Vec<u8>) -> String {
    if line_buf.last() == Some(&b'\r') {
        line_buf.pop();
    }

    let taken = mem::take(line_buf);

    match String::from_utf8(taken) {
        Ok(text) => text,
        Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
    }
}
