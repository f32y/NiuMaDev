use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;

use nmd_chat::stdio_transport::{StdioIncoming, StdioLineTransport, StdioTransportConfig};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream, ReadHalf,
    WriteHalf, duplex, split,
};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::DEFAULT_WAIT;

pub type DuplexSplit = (
    ReadHalf<DuplexStream>,
    WriteHalf<DuplexStream>,
    ReadHalf<DuplexStream>,
    WriteHalf<DuplexStream>,
);

pub type DuplexStdioTransport = (
    Arc<StdioLineTransport>,
    mpsc::Receiver<StdioIncoming>,
    ReadHalf<DuplexStream>,
    WriteHalf<DuplexStream>,
);

pub fn split_duplex(buf_size: usize) -> DuplexSplit {
    let (left, right) = duplex(buf_size);
    let (left_read, left_write) = split(left);
    let (right_read, right_write) = split(right);
    (left_read, left_write, right_read, right_write)
}

pub fn start_duplex_stdio_transport(
    buf_size: usize,
    config: StdioTransportConfig,
) -> DuplexStdioTransport {
    let (client_read, client_write, peer_read, peer_write) = split_duplex(buf_size);
    let (transport, incoming_rx) = StdioLineTransport::start(client_read, client_write, config);
    (transport, incoming_rx, peer_read, peer_write)
}

#[derive(Clone)]
pub struct JsonLineTx(mpsc::UnboundedSender<Value>);

impl JsonLineTx {
    pub fn send(&self, msg: Value) {
        let _ = self.0.send(msg);
    }

    pub fn rpc_ok(&self, id: Value, result: Value) {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    pub fn rpc_err(&self, id: Value, code: i32, message: &str) {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        }));
    }

    pub fn rpc_notify(&self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    pub fn rpc_request(&self, id: Value, method: &str, params: Value) {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
    }
}

pub fn spawn_json_line_peer<R, W, F>(
    read_half: R,
    mut write_half: W,
    crash_rx: Option<oneshot::Receiver<()>>,
    mut on_msg: F,
) -> (JsonLineTx, JoinHandle<()>)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
    F: FnMut(Value, &JsonLineTx) + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let tx = JsonLineTx(out_tx);
    let reader_tx = tx.clone();

    let writer_handle = tokio::spawn(async move {
        let mut crash_rx = crash_rx;

        loop {
            let next_msg = if let Some(rx) = crash_rx.as_mut() {
                tokio::select! {
                    _ = rx => {
                        let _ = write_half.shutdown().await;
                        break;
                    }
                    msg = out_rx.recv() => msg,
                }
            } else {
                out_rx.recv().await
            };

            let Some(msg) = next_msg else {
                break;
            };
            let Ok(mut line) = serde_json::to_string(&msg) else {
                continue;
            };

            line.push('\n');

            if write_half.write_all(line.as_bytes()).await.is_err()
                || write_half.flush().await.is_err()
            {
                break;
            }
        }
    });

    let reader_handle = tokio::spawn(async move {
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();

        loop {
            line.clear();

            let Ok(bytes) = reader.read_line(&mut line).await else {
                break;
            };
            if bytes == 0 {
                break;
            }

            let trimmed = line.trim();

            if trimmed.is_empty() {
                continue;
            }

            if let Ok(msg) = serde_json::from_str::<Value>(trimmed) {
                on_msg(msg, &reader_tx);
            }
        }

        drop(reader_tx);
        writer_handle.abort();
    });

    (tx, reader_handle)
}

pub fn str_field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

pub fn str_field_or<'a>(value: &'a Value, key: &str, default: &'a str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or(default)
}

pub fn str_path<'a>(mut value: &'a Value, path: &[&str]) -> &'a str {
    for &key in path {
        let Some(next) = value.get(key) else {
            return "";
        };
        value = next;
    }

    value.as_str().unwrap_or_default()
}

pub fn register_waiter<K: Eq + Hash>(
    waiters: &Mutex<HashMap<K, oneshot::Sender<Value>>>,
    key: K,
) -> oneshot::Receiver<Value> {
    let (tx, rx) = oneshot::channel();
    waiters.lock().insert(key, tx);
    rx
}

pub async fn await_reply(rx: oneshot::Receiver<Value>, label: &str) -> Value {
    timeout(DEFAULT_WAIT, rx)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
        .unwrap_or_else(|_| panic!("{label} channel closed"))
}

pub async fn await_optional_reply(rx: oneshot::Receiver<Value>) -> Value {
    timeout(DEFAULT_WAIT, rx)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(Value::Null)
}
