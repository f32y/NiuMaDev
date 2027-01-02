#![cfg(all(feature = "host", feature = "client"))]

//! Weak-network simulation benchmark suite for NiuMaDev v4 remote protocol.
//!
//! Run with `--nocapture` to inspect the full quantitative report:
//! ```text
//! cargo test -p nmd_remote --features "host,client" --test weak_network_bench -- --nocapture
//! ```

use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener as StdTcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nmd_base::FieldUpdate;
use nmd_base::id::{ChatId, ToolCallId, TranscriptItemId, WorkspaceId};
use nmd_chat::harness::MockHarness;
use nmd_chat::runtime::{ChatRuntime, ChatRuntimeConfig};
use nmd_protocol::chat::{
    AssistantMessageItem, ThoughtItem, ToolCallItem, ToolCallStatus, ToolCallType, ToolDiff,
    ToolDiffChangeType, TranscriptItem, UserMessageItem,
};
use nmd_protocol::workspace::WorkspaceType;
use nmd_relay_server::auth::sha256_hex;
use nmd_relay_server::{
    AccessKeysSource, RelayServer, RelayServerConfig, RelayWebTransportConfig, RelayWebTransportTls,
};
use nmd_remote::{
    ClientHostEvent, ClientIdentityMeta, ClientSecretStore, HostConnectionState, NetworkPreference,
    PairedHostRecord, PairedHostStore, PersistentTlsSessionStore, RelayQuicMuxPool,
    RelayWebTransportEndpoint, RelayWsMuxPool, RemoteHostClient, RemoteHostService, pair_with_uri,
};
use nmd_remote_core::DeviceKey;
use nmd_remote_core::protocol::{
    RemoteAttachResult, RemoteCatalogCursor, RemoteCommand, RemoteConnectionPath,
    RemoteDevicePlatform, RemoteEvent, RemoteHostConfigUpdate, RemoteInitialChatAttach,
    RemoteItemDetailField, RemoteRelayHint, RemoteRelayStatus, RemoteTranscriptItemDetail,
};
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::records::{ChatRecord, WorkspaceConfig};
use parking_lot::RwLock;
use tempfile::{TempDir, tempdir};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::{Instant as TokioInstant, sleep, sleep_until, timeout};

// ---------------------------------------------------------------------------
// Deterministic weak-network simulator (RTT + Bandwidth Cap + Packet Loss)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct LinkProfile {
    /// Simulated round-trip propagation delay (half applied in each direction).
    rtt: Duration,
    /// Per-direction bandwidth ceiling in bits per second (e.g., 500_000 = 500 Kbps).
    bandwidth_bps: u64,
    /// Packet loss probability in basis points out of 10_000 (300 = 3.00%).
    loss_rate_bps: u32,
    /// Deterministic PRNG seed for reproducible packet loss patterns.
    seed: u64,
}

impl LinkProfile {
    fn one_way(&self) -> Duration {
        self.rtt / 2
    }

    fn serialization_delay(&self, bytes: usize) -> Duration {
        if self.bandwidth_bps == 0 || bytes == 0 {
            return Duration::ZERO;
        }
        let bits = (bytes as f64) * 8.0;
        Duration::from_secs_f64(bits / (self.bandwidth_bps as f64))
    }
}

struct Xorshift64(u64);

impl Xorshift64 {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn hit_bps(&mut self, bps: u32) -> bool {
        if bps == 0 {
            return false;
        }
        (self.next_u64() % 10_000) < u64::from(bps)
    }
}

#[derive(Default)]
struct LinkCounters {
    tx_bytes: AtomicU64,
    rx_bytes: AtomicU64,
    tx_packets: AtomicU64,
    rx_packets: AtomicU64,
    dropped_packets: AtomicU64,
}

#[derive(Debug, Clone, Copy)]
struct LinkCountersSnapshot {
    tx_bytes: u64,
    rx_bytes: u64,
    tx_packets: u64,
    rx_packets: u64,
    dropped_packets: u64,
}

impl LinkCountersSnapshot {
    fn total_bytes(self) -> u64 {
        self.tx_bytes + self.rx_bytes
    }

    fn total_packets(self) -> u64 {
        self.tx_packets + self.rx_packets
    }
}

impl LinkCounters {
    fn reset(&self) {
        self.tx_bytes.store(0, Ordering::Relaxed);
        self.rx_bytes.store(0, Ordering::Relaxed);
        self.tx_packets.store(0, Ordering::Relaxed);
        self.rx_packets.store(0, Ordering::Relaxed);
        self.dropped_packets.store(0, Ordering::Relaxed);
    }

    fn snapshot(&self) -> LinkCountersSnapshot {
        LinkCountersSnapshot {
            tx_bytes: self.tx_bytes.load(Ordering::Relaxed),
            rx_bytes: self.rx_bytes.load(Ordering::Relaxed),
            tx_packets: self.tx_packets.load(Ordering::Relaxed),
            rx_packets: self.rx_packets.load(Ordering::Relaxed),
            dropped_packets: self.dropped_packets.load(Ordering::Relaxed),
        }
    }
}

/// In-process TCP impairment proxy simulating RTT, bandwidth ceiling, TCP 3-way handshake RTT,
/// and per-MSS packet loss retransmission stalls (modeling TCP head-of-line blocking).
struct ImpairedTcpProxy {
    local_addr: SocketAddr,
    profile: Arc<RwLock<LinkProfile>>,
    counters: Arc<LinkCounters>,
    shutdown_tx: watch::Sender<bool>,
}

impl ImpairedTcpProxy {
    async fn start(upstream: SocketAddr, profile: LinkProfile) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind impaired TCP proxy");
        let local_addr = listener.local_addr().unwrap();
        let profile = Arc::new(RwLock::new(profile));
        let counters = Arc::new(LinkCounters::default());
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let profile_clone = Arc::clone(&profile);
        let counters_clone = Arc::clone(&counters);

        tokio::spawn(async move {
            let mut conn_idx: u64 = 0;

            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }

                    accepted = listener.accept() => {
                        let Ok((client_stream, _)) = accepted else {
                            break;
                        };

                        conn_idx = conn_idx.wrapping_add(1);
                        let p = Arc::clone(&profile_clone);
                        let c = Arc::clone(&counters_clone);

                        tokio::spawn(async move {
                            let _ = client_stream.set_nodelay(true);

                            // Loopback TCP SYN/SYN-ACK finishes in ~0.1ms; inject 1 simulated
                            // TCP handshake RTT before forwarding the first application byte.
                            let syn_rtt = p.read().rtt;

                            if !syn_rtt.is_zero() {
                                sleep(syn_rtt).await;
                            }

                            let Ok(upstream_stream) = TcpStream::connect(upstream).await else {
                                return;
                            };

                            let _ = upstream_stream.set_nodelay(true);

                            let (c_rx, c_tx) = client_stream.into_split();
                            let (u_rx, u_tx) = upstream_stream.into_split();

                            let p_up = Arc::clone(&p);
                            let c_up = Arc::clone(&c);

                            let t1 = tokio::spawn(pipe_tcp_direction(
                                c_rx,
                                u_tx,
                                p_up,
                                c_up,
                                true,
                                conn_idx.wrapping_mul(31),
                            ));

                            let t2 = tokio::spawn(pipe_tcp_direction(
                                u_rx,
                                c_tx,
                                p,
                                c,
                                false,
                                conn_idx.wrapping_mul(97),
                            ));

                            let _ = tokio::join!(t1, t2);
                        });
                    }
                }
            }
        });

        Self {
            local_addr,
            profile,
            counters,
            shutdown_tx,
        }
    }

    fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    fn set_profile(&self, profile: LinkProfile) {
        *self.profile.write() = profile;
    }

    fn reset_counters(&self) {
        self.counters.reset();
    }

    fn counters(&self) -> LinkCountersSnapshot {
        self.counters.snapshot()
    }

    fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

async fn pipe_tcp_direction(
    mut reader: OwnedReadHalf,
    mut writer: OwnedWriteHalf,
    profile: Arc<RwLock<LinkProfile>>,
    counters: Arc<LinkCounters>,
    is_tx: bool,
    seed_salt: u64,
) {
    let (tx, mut rx) = mpsc::unbounded_channel::<(TokioInstant, Vec<u8>)>();

    let writer_task = tokio::spawn(async move {
        while let Some((deliver_at, chunk)) = rx.recv().await {
            if deliver_at > TokioInstant::now() {
                sleep_until(deliver_at).await;
            }
            if writer.write_all(&chunk).await.is_err() {
                break;
            }
        }

        let _ = writer.shutdown().await;
    });

    // 1400-byte MSS segments so pacing and per-segment loss stalls match real TCP MTU behavior.
    let mut buf = [0u8; 1400];
    let mut pacing_clock = TokioInstant::now();
    let initial_seed = profile.read().seed ^ seed_salt ^ if is_tx { 0x1111 } else { 0x2222 };
    let mut rng = Xorshift64::new(initial_seed);

    while let Ok(n) = reader.read(&mut buf).await {
        if n == 0 {
            break;
        }

        let prof = *profile.read();
        let now = TokioInstant::now();
        let ser_delay = prof.serialization_delay(n);
        pacing_clock = pacing_clock.max(now) + ser_delay;

        if is_tx {
            counters.tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
            counters.tx_packets.fetch_add(1, Ordering::Relaxed);
        } else {
            counters.rx_bytes.fetch_add(n as u64, Ordering::Relaxed);
            counters.rx_packets.fetch_add(1, Ordering::Relaxed);
        }

        // Model TCP packet loss as a 1-RTT retransmission stall that delays this segment and all
        // subsequent in-order bytes (TCP head-of-line blocking).
        if rng.hit_bps(prof.loss_rate_bps) {
            counters.dropped_packets.fetch_add(1, Ordering::Relaxed);
            pacing_clock += prof.rtt;
        }

        let deliver_at = pacing_clock + prof.one_way();

        if tx.send((deliver_at, buf[..n].to_vec())).is_err() {
            break;
        }
    }

    drop(tx);
    let _ = writer_task.await;
}

/// In-process UDP impairment proxy simulating real QUIC weak-network links:
/// propagation delay (`rtt / 2` each way), bandwidth ceiling, and REAL UDP datagram drops.
struct ImpairedUdpProxy {
    local_addr: SocketAddr,
    profile: Arc<RwLock<LinkProfile>>,
    counters: Arc<LinkCounters>,
    shutdown_tx: watch::Sender<bool>,
}

impl ImpairedUdpProxy {
    async fn start(upstream: SocketAddr, profile: LinkProfile) -> Self {
        let client_sock = Arc::new(
            UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .expect("bind impaired UDP proxy"),
        );
        let local_addr = client_sock.local_addr().unwrap();
        let profile = Arc::new(RwLock::new(profile));
        let counters = Arc::new(LinkCounters::default());
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let profile_clone = Arc::clone(&profile);
        let counters_clone = Arc::clone(&counters);

        tokio::spawn(async move {
            let mut clients: HashMap<SocketAddr, mpsc::UnboundedSender<(TokioInstant, Vec<u8>)>> =
                HashMap::new();
            let mut buf = vec![0u8; 65_535];
            let mut c2s_pacing = TokioInstant::now();
            let mut c2s_rng = Xorshift64::new(profile_clone.read().seed ^ 0xA5A5_5A5A);

            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }

                    recv = client_sock.recv_from(&mut buf) => {
                        let Ok((n, client_addr)) = recv else {
                            break;
                        };

                        let prof = *profile_clone.read();
                        counters_clone.tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
                        counters_clone.tx_packets.fetch_add(1, Ordering::Relaxed);

                        let now = TokioInstant::now();
                        c2s_pacing = c2s_pacing.max(now) + prof.serialization_delay(n);

                        if c2s_rng.hit_bps(prof.loss_rate_bps) {
                            counters_clone.dropped_packets.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }

                        let deliver_at = c2s_pacing + prof.one_way();
                        let payload = buf[..n].to_vec();

                        let sender = match clients.get(&client_addr) {
                            Some(tx) if !tx.is_closed() => tx.clone(),
                            _ => {
                                let Ok(up_sock) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await else {
                                    continue;
                                };
                                if up_sock.connect(upstream).await.is_err() {
                                    continue;
                                }

                                let up_sock = Arc::new(up_sock);
                                let (c2s_tx, mut c2s_rx) =
                                    mpsc::unbounded_channel::<(TokioInstant, Vec<u8>)>();

                                // Client -> Upstream delayed sender
                                let up_send = Arc::clone(&up_sock);

                                tokio::spawn(async move {
                                    while let Some((at, pkt)) = c2s_rx.recv().await {
                                        if at > TokioInstant::now() {
                                            sleep_until(at).await;
                                        }
                                        if up_send.send(&pkt).await.is_err() {
                                            break;
                                        }
                                    }
                                });

                                // Upstream -> Client reader + delayed sender
                                let up_recv = Arc::clone(&up_sock);
                                let down_sock = Arc::clone(&client_sock);
                                let p_down = Arc::clone(&profile_clone);
                                let c_down = Arc::clone(&counters_clone);
                                let mut s2c_shutdown = shutdown_rx.clone();

                                tokio::spawn(async move {
                                    let (s2c_tx, mut s2c_rx) =
                                        mpsc::unbounded_channel::<(TokioInstant, Vec<u8>)>();

                                    tokio::spawn(async move {
                                        while let Some((at, pkt)) = s2c_rx.recv().await {
                                            if at > TokioInstant::now() {
                                                sleep_until(at).await;
                                            }
                                            if down_sock.send_to(&pkt, client_addr).await.is_err() {
                                                break;
                                            }
                                        }
                                    });

                                    let mut rbuf = vec![0u8; 65_535];
                                    let mut s2c_pacing = TokioInstant::now();
                                    let mut s2c_rng = Xorshift64::new(
                                        p_down.read().seed ^ u64::from(client_addr.port()) ^ 0x5A5A_A5A5,
                                    );

                                    loop {
                                        tokio::select! {
                                            changed = s2c_shutdown.changed() => {
                                                if changed.is_err() || *s2c_shutdown.borrow() {
                                                    break;
                                                }
                                            }

                                            got = up_recv.recv(&mut rbuf) => {
                                                let Ok(m) = got else {
                                                    break;
                                                };

                                                let p = *p_down.read();
                                                c_down.rx_bytes.fetch_add(m as u64, Ordering::Relaxed);
                                                c_down.rx_packets.fetch_add(1, Ordering::Relaxed);

                                                let now = TokioInstant::now();
                                                s2c_pacing = s2c_pacing.max(now) + p.serialization_delay(m);

                                                if s2c_rng.hit_bps(p.loss_rate_bps) {
                                                    c_down.dropped_packets.fetch_add(1, Ordering::Relaxed);
                                                    continue;
                                                }

                                                let at = s2c_pacing + p.one_way();

                                                if s2c_tx.send((at, rbuf[..m].to_vec())).is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                });

                                clients.insert(client_addr, c2s_tx.clone());

                                c2s_tx
                            }
                        };

                        let _ = sender.send((deliver_at, payload));
                    }
                }
            }
        });

        Self {
            local_addr,
            profile,
            counters,
            shutdown_tx,
        }
    }

    fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    fn set_profile(&self, profile: LinkProfile) {
        *self.profile.write() = profile;
    }

    fn reset_counters(&self) {
        self.counters.reset();
    }

    fn counters(&self) -> LinkCountersSnapshot {
        self.counters.snapshot()
    }

    fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

// ---------------------------------------------------------------------------
// Test harness helpers
// ---------------------------------------------------------------------------

fn free_loopback_port() -> u16 {
    StdTcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct BenchHost {
    dir: TempDir,
    db: Database,
    runtime: Arc<ChatRuntime>,
    host: RemoteHostService,
}

impl BenchHost {
    async fn start() -> Self {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).unwrap());
        let html_renders = Arc::new(HtmlRenderStore::open(dir.path().join("html")).unwrap());

        let runtime = ChatRuntime::start(ChatRuntimeConfig::new(
            db.clone(),
            Arc::clone(&blobs),
            Arc::clone(&html_renders),
            MockHarness::registry_with_default_profiles(),
        ))
        .await
        .unwrap();

        let host = RemoteHostService::start_with_options(
            Arc::clone(&runtime),
            "4.0.0-bench".to_string(),
            Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            false,
        )
        .await
        .unwrap();

        Self {
            dir,
            db,
            runtime,
            host,
        }
    }

    async fn seed_workspace_and_chats(
        &self,
        ws_id: &str,
        ws_name: &str,
        chat_count: usize,
    ) -> Vec<ChatRecord> {
        let provider = self
            .runtime
            .ensure_default_providers()
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();

        let workspace = WorkspaceConfig {
            id: WorkspaceId::from(ws_id),
            name: ws_name.to_string(),
            root_path: self.dir.path().to_string_lossy().into_owned(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: Some(provider.id.clone()),
            workspace_type: WorkspaceType::Standard,
            bot_id: None,
            temporary: false,
            pinned: false,
            created_at_ms: 100,
            updated_at_ms: 100,
        };

        self.runtime
            .upsert_workspace(&workspace, Some(0))
            .await
            .unwrap();

        let mut chats = Vec::with_capacity(chat_count);

        for i in 0..chat_count {
            let chat = self
                .runtime
                .create_local_chat(
                    &workspace.id,
                    &provider,
                    workspace.root_path.clone(),
                    Some(format!(
                        "Benchmark Session #{:02} — Remote Weak Network",
                        i + 1
                    )),
                )
                .await
                .unwrap();
            chats.push(chat);
        }

        chats
    }

    /// Seeds a realistic heavy coding transcript (40 items across 10 turns) containing verbose
    /// tool outputs, multi-hunk file diffs, and settled thought blocks.
    /// Returns `(raw_unprojected_json_bytes, sample_tool_item_id, sample_diff_path)`.
    async fn seed_heavy_transcript(&self, chat_id: &ChatId) -> (usize, TranscriptItemId, String) {
        let mut items = Vec::with_capacity(40);
        let mut sample_tool_id = None;
        let mut sample_diff_path = String::new();

        for turn in 1..=10u32 {
            let base_ts = u64::from(turn) * 10_000;
            let file_path = format!("crates/app/src/module_{turn:02}.rs");

            items.push(TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from(format!("u-{turn}")),
                turn,
                text: format!("Please refactor module_{turn:02}.rs and run verification tests."),
                text_bytes: None,
                text_omitted: false,
                attachments: Vec::new(),
                references: None,
                async_question_replies: None,
                created_at_ms: base_ts,
            })));

            let big_thought: String = (0..60)
                .map(|k| {
                    format!(
                        "Turn {turn} reasoning step {k}: analyzing lifetime bounds, borrow splits, and GPUI redraw impact across workspace crates.\n"
                    )
                })
                .collect();

            items.push(TranscriptItem::Thought(Box::new(ThoughtItem {
                id: TranscriptItemId::from(format!("th-{turn}")),
                turn,
                text: big_thought,
                text_bytes: None,
                text_omitted: false,
                streaming: false,
                created_at_ms: base_ts + 100,
            })));

            let old_file: String = (1..=90)
                .map(|line| {
                    format!(
                        "    let old_metric_{line:03} = compute_legacy_pipeline(ctx, {turn}, {line});\n"
                    )
                })
                .collect();

            let new_file: String = (1..=90)
                .map(|line| {
                    format!(
                        "    let v4_metric_{line:03} = compute_streamlined_pipeline(ctx, {turn}, {line}, true);\n"
                    )
                })
                .collect();

            let big_input = format!(
                "{{\"path\":\"{file_path}\",\"patch_notes\":\"{}\"}}",
                "structured refactor payload ".repeat(140)
            );

            let big_output: String = (0..180)
                .map(|k| {
                    format!(
                        "   Compiling nmd_crate_{k:03} v4.0.0 — ok (checked {turn} invariants, 0 warnings)\n"
                    )
                })
                .collect();

            let tool_id = TranscriptItemId::from(format!("tc-{turn}"));

            if sample_tool_id.is_none() {
                sample_tool_id = Some(tool_id.clone());
                sample_diff_path = file_path.clone();
            }

            items.push(TranscriptItem::ToolCall(Arc::new(ToolCallItem {
                id: tool_id,
                turn,
                tool_call_id: ToolCallId::from(format!("call-{turn}")),
                name: "edit_file".to_string(),
                title: format!("Edit {file_path}"),
                tool_type: ToolCallType::Edit,
                status: ToolCallStatus::Completed,
                locations: Vec::new(),
                diffs: Some(vec![ToolDiff {
                    path: file_path,
                    old_text: Some(old_file),
                    new_text: new_file,
                    change_type: Some(ToolDiffChangeType::Edited),
                    truncated: None,
                    precomputed: None,
                    detail_omitted: false,
                }]),
                images: None,
                html_render: None,
                input_text: Some(Arc::from(big_input.as_str())),
                input_bytes: None,
                input_omitted: false,
                output_text: Some(Arc::from(big_output.as_str())),
                output_bytes: None,
                output_omitted: false,
                exit_code: Some(0),
                input_summary: None,
                local_image_paths: None,
                mcp_target: None,
                is_internal_progress: false,
                focus_label: None,
                created_at_ms: base_ts + 200,
            })));

            items.push(TranscriptItem::AssistantMessage(Box::new(
                AssistantMessageItem {
                    id: TranscriptItemId::from(format!("a-{turn}")),
                    turn,
                    text: format!(
                        "Updated `crates/app/src/module_{turn:02}.rs` and confirmed unit tests pass."
                    ),
                    text_bytes: None,
                    text_omitted: false,
                    images: None,
                    async_questions: None,
                    streaming: false,
                    created_at_ms: base_ts + 300,
                },
            )));
        }

        let raw_json_bytes = serde_json::to_vec(&items).unwrap().len();
        let chat_id_db = chat_id.clone();

        self.db
            .write(move |db| {
                for (seq, item) in items.iter().enumerate() {
                    db.upsert_transcript_item(&chat_id_db, seq, item)?;
                }
                Ok(())
            })
            .await
            .unwrap();

        (raw_json_bytes, sample_tool_id.unwrap(), sample_diff_path)
    }

    async fn attach_to_relay(&self, name: &str, relay_url: &str, access_key: &str) {
        self.host
            .update_config(RemoteHostConfigUpdate {
                enabled: Some(true),
                device_name: Some(name.to_string()),
                lan_enabled: Some(false),
                lan_port: Some(free_loopback_port()),
                lan_announce: Some(false),
                relay_url: FieldUpdate::Set(relay_url.to_string()),
                relay_access_key: FieldUpdate::Set(access_key.to_string()),
                ..RemoteHostConfigUpdate::default()
            })
            .await
            .expect("attach host to relay");

        timeout(Duration::from_secs(5), async {
            loop {
                if self.host.status().await.relay.status == RemoteRelayStatus::Connected {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("host connected to VPS relay");
    }
}

fn spawn_client(
    paired: &PairedHostRecord,
    client_key: DeviceKey,
    identity: ClientIdentityMeta,
    store: Arc<PairedHostStore>,
) -> (RemoteHostClient, broadcast::Receiver<ClientHostEvent>) {
    let (tx, rx) = broadcast::channel(128);

    let client = RemoteHostClient::spawn(
        paired.host_id.clone(),
        client_key,
        identity,
        store,
        NetworkPreference::LanOnly,
        tx,
    );

    (client, rx)
}

async fn wait_first_screen(
    events: &mut broadcast::Receiver<ClientHostEvent>,
) -> (Option<RemoteCatalogCursor>, usize) {
    let mut saw_ready = false;
    let mut saw_attach = false;
    let mut cursor = None;
    let mut l1_snapshot_json_bytes = 0usize;

    timeout(Duration::from_secs(10), async {
        while !(saw_ready && saw_attach) {
            if let Ok(ClientHostEvent::RemoteEvent { event, .. }) = events.recv().await {
                match *event {
                    RemoteEvent::HostReady { info } => {
                        cursor = info.catalog_cursor.clone();
                        saw_ready = true;
                    }
                    RemoteEvent::InitialChatAttached { result, .. } => {
                        if matches!(*result, RemoteAttachResult::Snapshot { .. }) {
                            l1_snapshot_json_bytes = serde_json::to_vec(&*result).unwrap().len();
                            saw_attach = true;
                        }
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("receive HostReady + InitialChatAttached");

    (cursor, l1_snapshot_json_bytes)
}

async fn wait_online(events: &mut broadcast::Receiver<ClientHostEvent>, label: &str) {
    timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(ClientHostEvent::StateChanged { state, .. }) = events.recv().await
                && matches!(
                    state,
                    HostConnectionState::Online {
                        path: RemoteConnectionPath::Relay
                    }
                )
            {
                break;
            }
        }
    })
    .await
    .expect(label);
}

fn percentile_ms(samples: &[Duration], pct: f64) -> f64 {
    assert!(!samples.is_empty());
    let mut sorted: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1000.0).collect();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[derive(Debug)]
struct BulkWithPingMetrics {
    bulk_elapsed_ms: f64,
    goodput_kbps: f64,
    ping_min_ms: f64,
    ping_p50_ms: f64,
    ping_p99_ms: f64,
    ping_max_ms: f64,
    net_bytes: u64,
    net_packets: u64,
    dropped_packets: u64,
}

async fn measure_bulk_with_concurrent_pings(
    client: &RemoteHostClient,
    ws_id: WorkspaceId,
    remote_rel_path: &str,
    expected_bytes: usize,
    counters_fn: impl Fn() -> LinkCountersSnapshot,
) -> BulkWithPingMetrics {
    let out_dir = tempdir().unwrap();
    let dest = out_dir.path().join("downloaded.bin");
    let client_for_dl = client.clone();
    let path_owned = remote_rel_path.to_string();

    let start = Instant::now();

    let dl_task = tokio::spawn(async move {
        client_for_dl
            .download_workspace_file(ws_id, path_owned, dest, None)
            .await
            .expect("bulk workspace file download succeeds under weak network")
    });

    // Wait briefly so bulk frames are actively saturating the 500 Kbps link.
    sleep(Duration::from_millis(220)).await;

    let mut ping_latencies = Vec::with_capacity(5);

    for _ in 0..5 {
        let t0 = Instant::now();
        let res = timeout(Duration::from_secs(6), client.request(RemoteCommand::Ping))
            .await
            .expect("control Ping timed out during bulk transfer")
            .expect("control Ping failed");
        assert_eq!(res["ok"].as_bool(), Some(true));
        ping_latencies.push(t0.elapsed());
        sleep(Duration::from_millis(120)).await;
    }

    let dl_result = timeout(Duration::from_secs(15), dl_task)
        .await
        .expect("bulk download timed out")
        .expect("bulk download task panicked");
    let bulk_elapsed = start.elapsed();
    assert_eq!(dl_result.byte_length, expected_bytes as u64);

    let snap = counters_fn();
    let goodput_kbps = (expected_bytes as f64 * 8.0) / bulk_elapsed.as_secs_f64() / 1000.0;

    BulkWithPingMetrics {
        bulk_elapsed_ms: bulk_elapsed.as_secs_f64() * 1000.0,
        goodput_kbps,
        ping_min_ms: percentile_ms(&ping_latencies, 0.0),
        ping_p50_ms: percentile_ms(&ping_latencies, 0.50),
        ping_p99_ms: percentile_ms(&ping_latencies, 0.99),
        ping_max_ms: percentile_ms(&ping_latencies, 1.0),
        net_bytes: snap.total_bytes(),
        net_packets: snap.total_packets(),
        dropped_packets: snap.dropped_packets,
    }
}

// ---------------------------------------------------------------------------
// End-to-end weak-network benchmark suite (250ms RTT, 500 Kbps, 3% Loss)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v4_weak_network_simulation_benchmark() {
    const ACCESS_KEY: &str = "weak-net-bench-access-key-0123456789abcdef";
    const BENCH_RTT: Duration = Duration::from_millis(250);
    const BENCH_BW_BPS: u64 = 500_000; // 500 Kbps
    const BENCH_LOSS_BPS: u32 = 300; // 3.00%

    let clean_slow_link = LinkProfile {
        rtt: BENCH_RTT,
        bandwidth_bps: BENCH_BW_BPS,
        loss_rate_bps: 0,
        seed: 0x4E4D_4456_3400_0001,
    };

    let lossy_weak_link = LinkProfile {
        rtt: BENCH_RTT,
        bandwidth_bps: BENCH_BW_BPS,
        loss_rate_bps: BENCH_LOSS_BPS,
        seed: 0x4E4D_4456_3400_0002,
    };

    // 1. Boot dual-ALPN VPS Relay + TCP/UDP impaired proxies + 2 Hosts.
    let keys_json = format!(r#"{{"bench":"{}"}}"#, sha256_hex(ACCESS_KEY.as_bytes()));

    let relay = RelayServer::bind(RelayServerConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        access_keys: AccessKeysSource::InlineJson(keys_json),
        ticket_secret: Some("weak-net-bench-ticket".to_string()),
        cors_origins: Some("https://nmd.f32.io".to_string()),
        trusted_proxies: RelayServerConfig::default_trusted_proxies(),
        bindings_path: None,
        accept_timeout: Duration::from_secs(10),
        webtransport: Some(RelayWebTransportConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            tls: RelayWebTransportTls::SelfSigned {
                subject_alt_names: vec!["localhost".to_string(), "127.0.0.1".to_string()],
            },
        }),
    })
    .await
    .expect("bind benchmark VPS relay");

    let direct_relay_url = format!("http://{}", relay.local_addr());
    let wt_addr = relay.wt_local_addr().expect("relay QUIC addr");
    let wt_hash = relay
        .wt_cert_sha256_b64url()
        .expect("relay QUIC cert hash")
        .to_string();

    let tcp_proxy = ImpairedTcpProxy::start(relay.local_addr(), clean_slow_link).await;
    let udp_proxy = ImpairedUdpProxy::start(wt_addr, clean_slow_link).await;

    let host_a = BenchHost::start().await;
    let host_b = BenchHost::start().await;

    // Seed 30 chats on Host A (realistic catalog) + 40 heavy transcript items on Chat #1.
    let chats_a = host_a
        .seed_workspace_and_chats("ws-bench-a", "Bench Workspace A", 30)
        .await;
    let heavy_chat = chats_a[0].clone();
    let (raw_v3_transcript_bytes, sample_tool_id, sample_diff_path) =
        host_a.seed_heavy_transcript(&heavy_chat.chat_id).await;

    // Seed a 160 KiB incompressible binary file on Host A for bulk-vs-control HoL benchmark.
    let bulk_size = 160 * 1024;
    let mut bulk_rng = Xorshift64::new(0xBEEF_CAFE_1234_5678);
    let bulk_payload: Vec<u8> = (0..bulk_size)
        .map(|_| (bulk_rng.next_u64() & 0xff) as u8)
        .collect();
    fs::write(host_a.dir.path().join("weak_net_blob.bin"), &bulk_payload).unwrap();

    host_a
        .attach_to_relay("Bench Host Alpha", &direct_relay_url, ACCESS_KEY)
        .await;
    host_b
        .attach_to_relay("Bench Host Beta", &direct_relay_url, ACCESS_KEY)
        .await;

    // Allow both hosts' warm standby sockets to register.
    sleep(Duration::from_millis(150)).await;

    // Pair one client device with both Host A and Host B.
    let client_dir = tempdir().unwrap();
    let secrets =
        ClientSecretStore::open_with_key(client_dir.path().to_path_buf(), [0x77u8; 32]).unwrap();
    let store = Arc::new(PairedHostStore::open(secrets).unwrap());
    let client_key = store.load_or_create_device_key().unwrap();

    let identity = ClientIdentityMeta {
        device_name: "WeakNet Bench Client".to_string(),
        platform: RemoteDevicePlatform::Ios,
        app_version: "4.0.0".to_string(),
    };

    let pairing_a = host_a.host.start_pairing().await.unwrap();
    let pairing_b = host_b.host.start_pairing().await.unwrap();

    let mut rec_a_ws = pair_with_uri(&client_key, &identity, &pairing_a.pairing_uri)
        .await
        .expect("pair host A");
    let mut rec_b_quic = pair_with_uri(&client_key, &identity, &pairing_b.pairing_uri)
        .await
        .expect("pair host B");

    // -----------------------------------------------------------------------
    // Benchmark 1A: VPS Relay WS Mux (/v4/client/mux Upgrade piggyback + single-conn Host B reuse)
    // -----------------------------------------------------------------------
    let shared_ws_mux_pool = RelayWsMuxPool::spawn();

    rec_a_ws.lan_addresses.clear();
    rec_a_ws.lan_wss_urls.clear();

    rec_a_ws.relay = Some(RemoteRelayHint {
        url: format!("http://{}", tcp_proxy.local_addr()),
        access_key: ACCESS_KEY.to_string(),
        fallback_urls: Vec::new(),
    });

    let mut rec_b_ws = rec_b_quic.clone();
    rec_b_ws.lan_addresses.clear();
    rec_b_ws.lan_wss_urls.clear();

    rec_b_ws.relay = Some(RemoteRelayHint {
        url: format!("http://{}", tcp_proxy.local_addr()),
        access_key: ACCESS_KEY.to_string(),
        fallback_urls: Vec::new(),
    });

    store.upsert(rec_a_ws.clone()).unwrap();
    store.upsert(rec_b_ws.clone()).unwrap();

    tcp_proxy.reset_counters();

    let (ws_client, mut ws_events) = spawn_client(
        &rec_a_ws,
        client_key.clone(),
        identity.clone(),
        Arc::clone(&store),
    );
    ws_client.set_relay_ws_mux_pool(Some(shared_ws_mux_pool.clone()));

    ws_client.set_initial_attach(Some(RemoteInitialChatAttach {
        chat_id: heavy_chat.chat_id.clone(),
        since_revision: None,
        page_size: Some(40),
    }));

    let t_ws = Instant::now();
    ws_client.set_network_preference(NetworkPreference::RelayOnly);
    ws_client.retry_now();
    let (ws_cursor, ws_l1_json_bytes) = wait_first_screen(&mut ws_events).await;
    let ws_first_screen_ms = t_ws.elapsed().as_secs_f64() * 1000.0;
    let ws_first_screen_net = tcp_proxy.counters();
    assert!(ws_cursor.is_some());

    // Host B reuses the SAME /v4/client/mux WebSocket -> 0 TCP/TLS/WS handshake RTTs (~1 RTT total!).
    let (ws_client_b, mut ws_events_b) = spawn_client(
        &rec_b_ws,
        client_key.clone(),
        identity.clone(),
        Arc::clone(&store),
    );
    ws_client_b.set_relay_ws_mux_pool(Some(shared_ws_mux_pool.clone()));

    let t_ws_mux_b = Instant::now();
    ws_client_b.set_network_preference(NetworkPreference::RelayOnly);
    ws_client_b.retry_now();
    wait_online(&mut ws_events_b, "Host B online via shared WS mux").await;
    let ws_mux_host_b_ms = t_ws_mux_b.elapsed().as_secs_f64() * 1000.0;

    let ping_ws_b = ws_client_b
        .request(RemoteCommand::Ping)
        .await
        .expect("Ping Host B over WS mux");
    assert_eq!(ping_ws_b["ok"].as_bool(), Some(true));

    let ws_mux_stats = shared_ws_mux_pool.stats();
    assert_eq!(
        ws_mux_stats.connections_established, 1,
        "Host A and Host B must share 1 /v4/client/mux WS connection: {ws_mux_stats:?}"
    );
    assert!(
        ws_mux_stats.reused_connection_channels >= 1,
        "Host B must reuse the existing WS mux connection: {ws_mux_stats:?}"
    );

    ws_client_b.shutdown();
    ws_client.shutdown();
    shared_ws_mux_pool.drop_active_connections().await;
    sleep(Duration::from_millis(120)).await;
    store.upsert(rec_a_ws.clone()).unwrap();

    tcp_proxy.reset_counters();

    let (cat_full_client, mut cat_full_events) = spawn_client(
        &rec_a_ws,
        client_key.clone(),
        identity.clone(),
        Arc::clone(&store),
    );
    cat_full_client.set_network_preference(NetworkPreference::RelayOnly);
    cat_full_client.retry_now();

    let mut cached_cursor = None;
    let mut host_ready_json_bytes = 0usize;

    timeout(Duration::from_secs(10), async {
        while cached_cursor.is_none() {
            if let Ok(ClientHostEvent::RemoteEvent { event, .. }) = cat_full_events.recv().await
                && let RemoteEvent::HostReady { info } = *event
            {
                host_ready_json_bytes = serde_json::to_vec(&*info).unwrap().len();
                cached_cursor = info.catalog_cursor.clone();
            }
        }
    })
    .await
    .expect("receive HostReady for full catalog baseline");

    let catalog_full_net = tcp_proxy.counters();
    assert!(
        catalog_full_net.rx_bytes > 0,
        "catalog full baseline must traverse impaired TCP proxy"
    );
    cat_full_client.shutdown();
    sleep(Duration::from_millis(120)).await;
    store.upsert(rec_a_ws.clone()).unwrap();

    // Fresh session WITH catalog_cursor -> HostDelta (304 unchanged)
    tcp_proxy.reset_counters();

    let (cat_delta_client, mut cat_delta_events) = spawn_client(
        &rec_a_ws,
        client_key.clone(),
        identity.clone(),
        Arc::clone(&store),
    );
    cat_delta_client.set_catalog_cursor(cached_cursor.clone());
    cat_delta_client.set_network_preference(NetworkPreference::RelayOnly);
    cat_delta_client.retry_now();

    let mut host_delta_json_bytes = 0usize;
    let mut saw_delta = false;

    timeout(Duration::from_secs(10), async {
        while !saw_delta {
            if let Ok(ClientHostEvent::RemoteEvent { event, .. }) = cat_delta_events.recv().await
                && let RemoteEvent::HostDelta { delta } = *event
            {
                assert!(delta.workspaces.is_none());
                assert!(delta.chats.as_ref().is_none_or(|c| c.is_empty()));
                host_delta_json_bytes = serde_json::to_vec(&*delta).unwrap().len();
                saw_delta = true;
            }
        }
    })
    .await
    .expect("receive HostDelta on unchanged catalog cursor");

    let catalog_delta_net = tcp_proxy.counters();
    assert!(
        catalog_delta_net.rx_bytes > 0,
        "catalog delta must traverse impaired TCP proxy"
    );

    // Keep `cat_delta_client` open to run the WS bulk+ping benchmark under 3% loss later!

    // -----------------------------------------------------------------------
    // Benchmark 1B / 1C / 1D: VPS Relay Native QUIC (Cold, 0-RTT Reconnect, Single-Conn Mux)
    // -----------------------------------------------------------------------
    let mut rec_a_quic = rec_a_ws.clone();

    rec_a_quic.relay = Some(RemoteRelayHint {
        url: String::new(),
        access_key: ACCESS_KEY.to_string(),
        fallback_urls: Vec::new(),
    });

    rec_b_quic.lan_addresses.clear();
    rec_b_quic.lan_wss_urls.clear();

    rec_b_quic.relay = Some(RemoteRelayHint {
        url: String::new(),
        access_key: ACCESS_KEY.to_string(),
        fallback_urls: Vec::new(),
    });

    // Use a separate paired client identity for QUIC so both WS and QUIC clients can run cleanly.
    let quic_dir = tempdir().unwrap();
    let quic_secrets =
        ClientSecretStore::open_with_key(quic_dir.path().to_path_buf(), [0x88u8; 32]).unwrap();
    let quic_store = Arc::new(PairedHostStore::open(quic_secrets).unwrap());
    let quic_key = quic_store.load_or_create_device_key().unwrap();

    let pairing_a2 = host_a.host.start_pairing().await.unwrap();
    let pairing_b2 = host_b.host.start_pairing().await.unwrap();

    let mut q_rec_a = pair_with_uri(&quic_key, &identity, &pairing_a2.pairing_uri)
        .await
        .unwrap();
    let mut q_rec_b = pair_with_uri(&quic_key, &identity, &pairing_b2.pairing_uri)
        .await
        .unwrap();

    for rec in [&mut q_rec_a, &mut q_rec_b] {
        rec.lan_addresses.clear();
        rec.lan_wss_urls.clear();

        rec.relay = Some(RemoteRelayHint {
            url: String::new(),
            access_key: ACCESS_KEY.to_string(),
            fallback_urls: Vec::new(),
        });

        quic_store.upsert(rec.clone()).unwrap();
    }

    let tls_session_store = PersistentTlsSessionStore::with_paired_store(Arc::clone(&quic_store));
    let shared_pool = RelayQuicMuxPool::spawn_with_session_store(Arc::clone(&tls_session_store));
    let wt_endpoint = RelayWebTransportEndpoint {
        url: format!("https://127.0.0.1:{}", udp_proxy.local_addr().port()),
        cert_hashes_b64url: vec![wt_hash],
    };

    // 1B. QUIC Cold connect + initial_attach (40 heavy items -> L1 + Raw Deflate)
    udp_proxy.reset_counters();

    let (quic_a, mut quic_a_events) = spawn_client(
        &q_rec_a,
        quic_key.clone(),
        identity.clone(),
        Arc::clone(&quic_store),
    );
    quic_a.set_relay_quic_mux_pool(Some(shared_pool.clone()));
    quic_a.set_relay_webtransport_endpoint(Some(wt_endpoint.clone()));

    quic_a.set_initial_attach(Some(RemoteInitialChatAttach {
        chat_id: heavy_chat.chat_id.clone(),
        since_revision: None,
        page_size: Some(40),
    }));

    let t_quic_cold = Instant::now();
    quic_a.set_network_preference(NetworkPreference::RelayOnly);
    quic_a.retry_now();
    let (_q_cursor, quic_l1_json_bytes) = wait_first_screen(&mut quic_a_events).await;
    let quic_cold_first_screen_ms = t_quic_cold.elapsed().as_secs_f64() * 1000.0;
    let quic_first_screen_net = udp_proxy.counters();
    assert_eq!(ws_l1_json_bytes, quic_l1_json_bytes);

    // 1D. Single-connection multiplexing: Host B opens a new QUIC Bi-Stream on the SAME connection.
    let (quic_b, mut quic_b_events) =
        spawn_client(&q_rec_b, quic_key, identity, Arc::clone(&quic_store));
    quic_b.set_relay_quic_mux_pool(Some(shared_pool.clone()));
    quic_b.set_relay_webtransport_endpoint(Some(wt_endpoint));

    let t_quic_mux = Instant::now();
    quic_b.set_network_preference(NetworkPreference::RelayOnly);
    quic_b.retry_now();
    wait_online(&mut quic_b_events, "Host B online via shared QUIC mux").await;
    let quic_mux_host_b_ms = t_quic_mux.elapsed().as_secs_f64() * 1000.0;

    let mux_stats = shared_pool.stats();
    assert_eq!(mux_stats.connections_established, 1);
    assert!(mux_stats.reused_connection_streams >= 1);

    // 1C. QUIC 0-RTT Reconnect + Session Resume (drop QUIC transport, preserve TLS 1.3 Ticket).
    // Wait briefly so the server's NewSessionTicket reaches the client over the 250ms RTT link.
    // Re-upsert q_rec_a so apply_host_hello's advertised direct HTTP relay URL cannot bypass udp_proxy.
    quic_store.upsert(q_rec_a.clone()).unwrap();
    sleep(Duration::from_millis(350)).await;
    quic_b.shutdown();
    shared_pool.drop_active_connections().await;

    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(ClientHostEvent::StateChanged { state, .. }) = quic_a_events.recv().await
                && !matches!(state, HostConnectionState::Online { .. })
            {
                break;
            }
        }
    })
    .await
    .expect("quic_a observes transport drop");

    udp_proxy.reset_counters();
    let t_quic_0rtt = Instant::now();
    quic_a.retry_now();
    wait_online(&mut quic_a_events, "quic_a reconnected via 0-RTT").await;
    let quic_0rtt_reconnect_ms = t_quic_0rtt.elapsed().as_secs_f64() * 1000.0;
    let quic_0rtt_net = udp_proxy.counters();
    assert!(
        quic_0rtt_net.total_bytes() > 0,
        "QUIC 0-RTT reconnect must traverse impaired UDP proxy"
    );

    timeout(Duration::from_secs(3), async {
        loop {
            if shared_pool.stats().zero_rtt_accepted >= 1 {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("QUIC 0-RTT accepted under 250ms RTT");

    // -----------------------------------------------------------------------
    // Benchmark 2B: L2 On-Demand Detail Fetch under 3% Packet Loss + 250ms RTT + 500 Kbps
    // -----------------------------------------------------------------------
    udp_proxy.set_profile(lossy_weak_link);
    tcp_proxy.set_profile(lossy_weak_link);

    udp_proxy.reset_counters();
    let t_l2 = Instant::now();

    let details: Vec<RemoteTranscriptItemDetail> = serde_json::from_value(
        quic_a
            .request(RemoteCommand::ChatGetItemDetails {
                chat_id: heavy_chat.chat_id.clone(),
                item_ids: vec![sample_tool_id.clone()],
                fields: vec![RemoteItemDetailField::Input, RemoteItemDetailField::Output],
            })
            .await
            .expect("L2 ChatGetItemDetails under 3% loss"),
    )
    .unwrap();

    let l2_item_ms = t_l2.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(details.len(), 1);
    assert!(details[0].output_text.as_deref().unwrap_or("").len() > 8_000);

    let t_diff = Instant::now();

    let diff_val = quic_a
        .request(RemoteCommand::ChatGetToolDiff {
            chat_id: heavy_chat.chat_id.clone(),
            item_id: sample_tool_id,
            path: sample_diff_path,
            include_full_texts: false,
        })
        .await
        .expect("L2 ChatGetToolDiff under 3% loss");

    let l2_diff_ms = t_diff.elapsed().as_secs_f64() * 1000.0;
    assert!(diff_val.get("precomputed").is_some());
    let l2_net = udp_proxy.counters();
    assert!(
        l2_net.total_bytes() > 0,
        "L2 detail requests must traverse impaired UDP proxy"
    );

    // -----------------------------------------------------------------------
    // Benchmark 4 & 5: Bulk 160 KiB Transfer + Concurrent Control Pings
    // under 250ms RTT, 500 Kbps, 3% Packet Loss (QUIC vs WS side-by-side!)
    // -----------------------------------------------------------------------
    udp_proxy.reset_counters();

    let quic_bulk = measure_bulk_with_concurrent_pings(
        &quic_a,
        heavy_chat.workspace_id.clone(),
        "weak_net_blob.bin",
        bulk_size,
        || udp_proxy.counters(),
    )
    .await;

    tcp_proxy.reset_counters();

    let ws_bulk = measure_bulk_with_concurrent_pings(
        &cat_delta_client,
        heavy_chat.workspace_id.clone(),
        "weak_net_blob.bin",
        bulk_size,
        || tcp_proxy.counters(),
    )
    .await;

    // -----------------------------------------------------------------------
    // Compute reductions & print quantitative benchmark table
    // -----------------------------------------------------------------------
    let transcript_l1_json_reduction_pct =
        (1.0 - (quic_l1_json_bytes as f64 / raw_v3_transcript_bytes as f64)) * 100.0;
    let transcript_net_reduction_pct =
        (1.0 - (ws_first_screen_net.total_bytes() as f64 / raw_v3_transcript_bytes as f64)) * 100.0;
    let catalog_json_reduction_pct =
        (1.0 - (host_delta_json_bytes as f64 / host_ready_json_bytes as f64)) * 100.0;
    let catalog_net_reduction_pct =
        (1.0 - (catalog_delta_net.rx_bytes as f64 / catalog_full_net.rx_bytes as f64)) * 100.0;

    let pool_stats = shared_pool.stats();
    let tls_stats = tls_session_store.stats();
    assert!(tls_stats.tickets_stored >= 1, "{tls_stats:?}");
    assert!(tls_stats.tickets_taken >= 1, "{tls_stats:?}");

    // Verify encrypted TLS kx_hint persistence survives cold store reopen.
    let reopened_secrets =
        ClientSecretStore::open_with_key(quic_dir.path().to_path_buf(), [0x88u8; 32]).unwrap();
    let reopened_store = Arc::new(PairedHostStore::open(reopened_secrets).unwrap());
    let reopened_tls = PersistentTlsSessionStore::with_paired_store(reopened_store);
    reopened_tls.wait_loaded().await;
    let cold_loaded_kx_hints = reopened_tls.stats().kx_hints_loaded;

    println!();
    println!("==============================================================================");
    println!(" NiuMaDev v4 Weak-Network Simulation Benchmark (RTT=250ms, BW=500Kbps, Loss=3%)");
    println!("==============================================================================");
    println!(
        "[1] Connect -> First Screen Interactive (HostReady + 40-item InitialChatAttach @ 250ms RTT, 500Kbps)"
    );

    println!(
        "    - VPS Relay WS Mux Cold (/v4/client/mux + piggyback): {:>7.1} ms  (tx+rx: {} B)",
        ws_first_screen_ms,
        ws_first_screen_net.total_bytes()
    );

    println!(
        "    - VPS Relay WS Mux Warm (Host B on shared WS conn)  : {:>7.1} ms  (conns={}, reused_ch={})",
        ws_mux_host_b_ms,
        ws_mux_stats.connections_established,
        ws_mux_stats.reused_connection_channels
    );

    println!(
        "    - VPS Relay QUIC Cold  (nmd-relay-v4 + 1-RTT + msg1): {:>7.1} ms  (tx+rx: {} B)",
        quic_cold_first_screen_ms,
        quic_first_screen_net.total_bytes()
    );

    println!(
        "    - VPS Relay QUIC 0-RTT (reconnect + Session Resume) : {:>7.1} ms  (tx+rx: {} B, 0-RTT accepted={}, tickets={}/{}, cold_kx_hints={})",
        quic_0rtt_reconnect_ms,
        quic_0rtt_net.total_bytes(),
        pool_stats.zero_rtt_accepted,
        tls_stats.tickets_taken,
        tls_stats.tickets_stored,
        cold_loaded_kx_hints
    );

    println!(
        "    - VPS Relay QUIC Mux   (Host B on shared QUIC conn) : {:>7.1} ms  (conns={}, reused_streams={})",
        quic_mux_host_b_ms, mux_stats.connections_established, mux_stats.reused_connection_streams
    );

    println!();
    println!("[2] First-Screen 40-Item Heavy Chat Payload Reduction (L1 Pruning + Raw Deflate)");
    println!(
        "    - Raw v3 full transcript JSON   : {:>7} B",
        raw_v3_transcript_bytes
    );
    println!(
        "    - v4 L1 projected JSON          : {:>7} B  (-{:.1}%)",
        quic_l1_json_bytes, transcript_l1_json_reduction_pct
    );

    println!(
        "    - v4 WS total tx+rx (Deflate+HS): {:>7} B  (-{:.1}% vs raw v3 JSON)",
        ws_first_screen_net.total_bytes(),
        transcript_net_reduction_pct
    );

    println!(
        "    - L2 On-Demand @ 3% loss        : ItemDetail={:.1} ms, ToolDiff={:.1} ms (tx+rx={} B, dropped={} pkts)",
        l2_item_ms,
        l2_diff_ms,
        l2_net.total_bytes(),
        l2_net.dropped_packets
    );

    println!();
    println!("[3] Reconnect Catalog Sync (30 Chats, catalogCursor 304 vs Full HostReady)");
    println!(
        "    - Full HostReady  : JSON={:>6} B, rx={:>6} B",
        host_ready_json_bytes, catalog_full_net.rx_bytes
    );

    println!(
        "    - 304 HostDelta   : JSON={:>6} B (-{:.1}%), rx={:>6} B (-{:.1}%)",
        host_delta_json_bytes,
        catalog_json_reduction_pct,
        catalog_delta_net.rx_bytes,
        catalog_net_reduction_pct
    );

    println!();
    println!("[4] Control Plane Ping Latency During Saturated 160 KiB Bulk Download");
    println!("    (250ms RTT, 500 Kbps Cap, 3% Packet Loss)");

    println!(
        "    - QUIC (real 3% UDP drop) : bulk={:>6.0} ms ({:>5.1} Kbps) | Ping min={:>5.1} p50={:>5.1} p99={:>5.1} max={:>5.1} ms | bytes={} pkts={} dropped={}",
        quic_bulk.bulk_elapsed_ms,
        quic_bulk.goodput_kbps,
        quic_bulk.ping_min_ms,
        quic_bulk.ping_p50_ms,
        quic_bulk.ping_p99_ms,
        quic_bulk.ping_max_ms,
        quic_bulk.net_bytes,
        quic_bulk.net_packets,
        quic_bulk.dropped_packets
    );

    println!(
        "    - WS   (3% TCP HoL stall) : bulk={:>6.0} ms ({:>5.1} Kbps) | Ping min={:>5.1} p50={:>5.1} p99={:>5.1} max={:>5.1} ms | bytes={} pkts={} stalls={}",
        ws_bulk.bulk_elapsed_ms,
        ws_bulk.goodput_kbps,
        ws_bulk.ping_min_ms,
        ws_bulk.ping_p50_ms,
        ws_bulk.ping_p99_ms,
        ws_bulk.ping_max_ms,
        ws_bulk.net_bytes,
        ws_bulk.net_packets,
        ws_bulk.dropped_packets
    );

    println!("==============================================================================");

    // Quantitative assertions matching the v4 weak-network acceptance targets:
    assert!(
        ws_first_screen_ms < 1_000.0,
        "v4 WS first screen should be < 1000ms at 250ms RTT, got {ws_first_screen_ms:.1}ms"
    );
    assert!(
        quic_cold_first_screen_ms < 1_000.0,
        "v4 QUIC cold first screen should be < 1000ms at 250ms RTT, got {quic_cold_first_screen_ms:.1}ms"
    );
    assert!(
        quic_0rtt_reconnect_ms < 600.0,
        "v4 QUIC 0-RTT reconnect should be ~1 RTT (< 600ms), got {quic_0rtt_reconnect_ms:.1}ms"
    );
    assert!(
        quic_mux_host_b_ms < 600.0,
        "v4 QUIC mux stream for Host B should be ~1 RTT (< 600ms), got {quic_mux_host_b_ms:.1}ms"
    );
    assert!(
        transcript_net_reduction_pct >= 90.0,
        "v4 L1 + Raw Deflate must cut first-screen heavy chat bytes by >= 90%, got {transcript_net_reduction_pct:.1}%"
    );
    assert!(
        catalog_json_reduction_pct >= 90.0,
        "v4 catalogCursor 304 delta must cut catalog JSON by >= 90%, got {catalog_json_reduction_pct:.1}%"
    );
    assert!(
        ws_mux_host_b_ms < 600.0,
        "v4 WS mux Host B should reuse existing WS in ~1 RTT (< 600ms), got {ws_mux_host_b_ms:.1}ms"
    );
    assert!(
        quic_bulk.ping_p99_ms < 1_500.0,
        "QUIC dual-stream isolation must keep control Ping p99 well below bulk HoL (< 1500ms), got {:.1}ms",
        quic_bulk.ping_p99_ms
    );
    assert!(
        quic_bulk.net_bytes >= bulk_size as u64,
        "QUIC bulk download must traverse impaired UDP proxy"
    );
    assert!(
        ws_bulk.net_bytes >= bulk_size as u64,
        "WS bulk download must traverse impaired TCP proxy"
    );

    // Clean teardown
    cat_delta_client.shutdown();
    quic_a.shutdown();
    tcp_proxy.shutdown();
    udp_proxy.shutdown();
    host_a.host.shutdown();
    host_b.host.shutdown();
    relay.shutdown().await;
}
