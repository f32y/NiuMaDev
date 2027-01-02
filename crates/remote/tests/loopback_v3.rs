#![cfg(all(feature = "host", feature = "client"))]

use std::fs;
use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use nmd_base::FieldUpdate;
use nmd_base::id::WorkspaceId;
use nmd_chat::harness::MockHarness;
use nmd_chat::runtime::{ChatRuntime, ChatRuntimeConfig};
use nmd_protocol::workspace::WorkspaceType;
use nmd_relay_server::auth::sha256_hex;
use nmd_relay_server::{
    AccessKeysSource, RelayServer, RelayServerConfig, RelayWebTransportConfig, RelayWebTransportTls,
};
use nmd_remote::{
    ClientHostEvent, ClientIdentityMeta, ClientSecretStore, HostConnectionState, NetworkPreference,
    PairedHostRecord, PairedHostStore, RelayWebTransportEndpoint, RemoteHostClient,
    RemoteHostService, RemoteTransportError, pair_with_uri,
};
use nmd_remote_core::protocol::{
    REMOTE_PROTOCOL_MAJOR, RemoteCapabilityScope, RemoteCapabilityScopes, RemoteClientHello,
    RemoteCommand, RemoteConnectionPath, RemoteControlMessage, RemoteDevicePlatform,
    RemoteErrorCode, RemoteEvent, RemoteHostConfigUpdate, RemoteHostHello, RemoteHostInfo,
    RemoteRelayHint, RemoteRelayStatus, RemoteResponseResult,
};
use nmd_remote_core::{
    DecodedTransportPacket, DeviceKey, EncryptedFrameCodec, FrameType, NoiseHandshake, PairingUri,
    Preface, PrefaceType, STREAM_CLOSE_OK, StreamClosePayload, build_noise_prologue,
    encode_init_packet, encode_stream_window_update,
};
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::records::{ChatRecord, WorkspaceConfig};
use tempfile::{TempDir, tempdir};
use tokio::sync::broadcast;
use tokio::time::{sleep, timeout};
use wtransport::tls::Sha256Digest;
use wtransport::{ClientConfig, Endpoint, RecvStream, SendStream};

fn free_loopback_port() -> u16 {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct TestRemoteHost {
    dir: TempDir,
    db: Database,
    html_renders: Arc<HtmlRenderStore>,
    runtime: Arc<ChatRuntime>,
    host: RemoteHostService,
}

impl TestRemoteHost {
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
            "3.0.0-test".to_string(),
            Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            false,
        )
        .await
        .unwrap();

        Self {
            dir,
            db,
            html_renders,
            runtime,
            host,
        }
    }

    async fn seed_workspace_and_chat(
        &self,
        ws_id: &str,
        ws_name: &str,
        chat_title: &str,
    ) -> ChatRecord {
        self.seed_workspace_at_path_and_chat(ws_id, ws_name, self.dir.path(), chat_title)
            .await
    }

    async fn seed_workspace_at_path_and_chat(
        &self,
        ws_id: &str,
        ws_name: &str,
        root: &Path,
        chat_title: &str,
    ) -> ChatRecord {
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
            root_path: root.to_string_lossy().into_owned(),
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

        self.runtime
            .create_local_chat(
                &workspace.id,
                &provider,
                workspace.root_path,
                Some(chat_title.to_string()),
            )
            .await
            .unwrap()
    }

    async fn pair_client(
        &self,
        secret_key: [u8; 32],
        device_name: &str,
        pairing_uri: &str,
    ) -> (
        DeviceKey,
        ClientIdentityMeta,
        Arc<PairedHostStore>,
        PairedHostRecord,
    ) {
        let client_secrets =
            ClientSecretStore::open_with_key(self.dir.path().join("mobile"), secret_key).unwrap();
        let client_store = Arc::new(PairedHostStore::open(client_secrets).unwrap());
        let client_key = client_store.load_or_create_device_key().unwrap();

        let identity = ClientIdentityMeta {
            device_name: device_name.to_string(),
            platform: RemoteDevicePlatform::Ios,
            app_version: "3.0.0".to_string(),
        };

        let paired = pair_with_uri(&client_key, &identity, pairing_uri)
            .await
            .unwrap();
        client_store.upsert(paired.clone()).unwrap();

        (client_key, identity, client_store, paired)
    }

    fn spawn_client(
        paired: &PairedHostRecord,
        client_key: DeviceKey,
        identity: ClientIdentityMeta,
        client_store: Arc<PairedHostStore>,
        network_pref: NetworkPreference,
    ) -> (RemoteHostClient, broadcast::Receiver<ClientHostEvent>) {
        let (events_tx, events_rx) = broadcast::channel(64);

        let client = RemoteHostClient::spawn(
            paired.host_id.clone(),
            client_key,
            identity,
            client_store,
            network_pref,
            events_tx,
        );

        (client, events_rx)
    }
}

async fn wait_client_state(
    events_rx: &mut broadcast::Receiver<ClientHostEvent>,
    mut predicate: impl FnMut(&HostConnectionState) -> bool,
    label: &str,
) {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(ClientHostEvent::StateChanged { state, .. }) = events_rx.recv().await
                && predicate(&state)
            {
                break;
            }
        }
    })
    .await
    .expect(label);
}

#[tokio::test]
async fn end_to_end_v3_pairing_rpc_blobs_html_and_revocation() {
    let env = TestRemoteHost::start().await;
    let chat = env
        .seed_workspace_and_chat("ws-1", "Demo Repo", "Test Remote Chat")
        .await;

    let status = env
        .host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("Loopback Mac".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(47491),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();
    assert!(status.enabled);
    assert_eq!(status.lan_addresses.len(), 1);

    let pairing = env.host.start_pairing().await.unwrap();
    assert!(pairing.pairing_uri.starts_with("nmd://pair?v=4&"));

    let (client_key, identity, client_store, paired_record) = env
        .pair_client([0x55u8; 32], "Test iPhone", &pairing.pairing_uri)
        .await;
    assert_eq!(paired_record.host_id, env.host.host_id());
    assert_eq!(paired_record.host_name, "Loopback Mac");

    let (client, mut events_rx) = TestRemoteHost::spawn_client(
        &paired_record,
        client_key.clone(),
        identity,
        client_store,
        NetworkPreference::Auto,
    );

    wait_client_state(
        &mut events_rx,
        |st| {
            matches!(st, HostConnectionState::Online { path } if *path == RemoteConnectionPath::Lan)
        },
        "client reached online",
    )
    .await;

    // Verify HostInfo RPC returns workspace, providers (without secrets), and chat.
    let info: RemoteHostInfo =
        serde_json::from_value(client.request(RemoteCommand::HostInfo).await.unwrap()).unwrap();
    assert_eq!(info.host_name, "Loopback Mac");
    assert_eq!(info.workspaces.len(), 1);
    assert!(!info.providers.is_empty());
    assert!(info.chats.iter().any(|c| c.chat_id == chat.chat_id));

    // Verify ChatRename RPC round-trip.
    client
        .request(RemoteCommand::ChatRename {
            chat_id: chat.chat_id.clone(),
            title: "Renamed From iOS".to_string(),
        })
        .await
        .unwrap();

    assert_eq!(
        env.runtime
            .get_chat(&chat.chat_id)
            .await
            .unwrap()
            .unwrap()
            .effective_title(),
        "Renamed From iOS"
    );

    // Verify binary Blob upload + download via BinaryChunk frames.
    let png_bytes = vec![
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
    ];
    let blob_ref = client
        .upload_blob("image/png".to_string(), png_bytes.clone())
        .await
        .unwrap();
    let (downloaded, meta) = client.download_blob(blob_ref.blob_id).await.unwrap();
    assert_eq!(downloaded, png_bytes);
    assert_eq!(meta.media_type, "image/png");

    // Verify HTML Render binary download.
    let html_ref = env.html_renders.put("<h1>Hello v3</h1>").unwrap();
    let (html_bytes, html_meta) = client
        .download_html_render(html_ref.render_id)
        .await
        .unwrap();
    let html_str = String::from_utf8(html_bytes).unwrap();
    assert!(html_str.contains("<h1>Hello v3</h1>"));
    assert!(html_str.contains("Content-Security-Policy"));
    assert!(html_meta.media_type.contains("text/html"));

    // Revoke device on host and assert client disconnects with Refused.
    assert!(
        env.host
            .revoke_device(&client_key.device_id())
            .await
            .unwrap()
    );

    wait_client_state(
        &mut events_rx,
        |st| matches!(st, HostConnectionState::Refused),
        "client observed revocation",
    )
    .await;

    client.shutdown();
    env.host.shutdown();
}

async fn wt_send_msg(send: &mut SendStream, payload: &[u8]) {
    let len = (payload.len() as u32).to_le_bytes();
    send.write_all(&len).await.unwrap();
    send.write_all(payload).await.unwrap();
}

async fn wt_recv_msg(recv: &mut RecvStream) -> Vec<u8> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await.unwrap();
    let len = u32::from_le_bytes(len_buf) as usize;
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await.unwrap();
    buf
}

#[tokio::test]
async fn end_to_end_v3_lan_webtransport_cert_hash_pairing_and_rpc() {
    let env = TestRemoteHost::start().await;

    let status = env
        .host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("WT Host".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(47471),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();
    assert!(status.lan_wt_active);
    assert_eq!(status.lan_wt_cert_hashes.len(), 1);

    let wt_addr = env
        .host
        .bound_lan_wt_addr()
        .expect("WebTransport UDP bound");
    let pairing = env.host.start_pairing().await.unwrap();
    let web_url = pairing
        .web_pairing_url
        .as_deref()
        .expect("web pairing link present");
    assert!(web_url.starts_with("https://nmd.f32.io/#pair="));
    let parsed = PairingUri::parse(web_url).unwrap();
    assert_eq!(parsed.lan_wt_cert_hashes.len(), 1);

    let hash_bytes: [u8; 32] = URL_SAFE_NO_PAD
        .decode(&parsed.lan_wt_cert_hashes[0])
        .unwrap()
        .try_into()
        .unwrap();

    let client_cfg = ClientConfig::builder()
        .with_bind_default()
        .with_server_certificate_hashes([Sha256Digest::new(hash_bytes)])
        .build();
    let wt_client = Endpoint::client(client_cfg).unwrap();
    let url = format!("https://127.0.0.1:{}/v4", wt_addr.port());
    let web_key = DeviceKey::generate().unwrap();

    let web_hello = |hello_ms| RemoteClientHello {
        device_name: "Chrome on Windows".to_string(),
        platform: RemoteDevicePlatform::Web,
        app_version: "4.0.0-web".to_string(),
        protocol_version: REMOTE_PROTOCOL_MAJOR,
        hello_ms,
        capabilities: Vec::new(),
        host_offer: None,
        catalog_cursor: None,
        resume: None,
        initial_attach: None,
    };

    // 1. Pair over WebTransport using v4 1-RTT Noise IKpsk1 + RemoteDevicePlatform::Web.
    {
        let conn = wt_client.connect(&url).await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap().await.unwrap();
        let offer = Preface::pairing_offer();
        let prologue = build_noise_prologue(PrefaceType::Pairing, &offer.encode()).unwrap();

        let mut hs = NoiseHandshake::initiator_ikpsk1(
            &web_key,
            &parsed.host_public_key,
            &parsed.psk,
            &prologue,
        )
        .unwrap();

        let msg1 = hs
            .write_message(&serde_json::to_vec(&web_hello(1000)).unwrap())
            .unwrap();
        wt_send_msg(&mut send, &encode_init_packet(offer, &msg1)).await;
        let msg2 = wt_recv_msg(&mut recv).await;
        let host_hello: RemoteHostHello =
            serde_json::from_slice(&hs.read_message(&msg2).unwrap()).unwrap();
        assert_eq!(host_hello.host_id, parsed.host_id);
        assert_eq!(host_hello.lan_wt_cert_hashes, parsed.lan_wt_cert_hashes);
    }

    // 2. Open an authenticated channel over WebTransport using v4 1-RTT Noise IK and send Ping RPC.
    {
        let conn = wt_client.connect(&url).await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap().await.unwrap();
        let offer = Preface::channel_offer();
        let prologue = build_noise_prologue(PrefaceType::Channel, &offer.encode()).unwrap();
        let mut hs =
            NoiseHandshake::initiator_ik(&web_key, &parsed.host_public_key, &prologue).unwrap();

        let msg1 = hs
            .write_message(&serde_json::to_vec(&web_hello(2000)).unwrap())
            .unwrap();
        wt_send_msg(&mut send, &encode_init_packet(offer, &msg1)).await;
        let msg2 = wt_recv_msg(&mut recv).await;
        let _host_hello: RemoteHostHello =
            serde_json::from_slice(&hs.read_message(&msg2).unwrap()).unwrap();
        let mut codec = EncryptedFrameCodec::new(hs.into_transport().unwrap());

        // First inbound message is HostReady event (transparently decompressed by codec).
        let ready_ct = wt_recv_msg(&mut recv).await;

        let DecodedTransportPacket::ControlJson(ready_payload) =
            codec.decrypt_packet_at_ms(&ready_ct, 100).unwrap()
        else {
            panic!("expected ControlJson HostReady packet");
        };

        let ready_msg: RemoteControlMessage = serde_json::from_slice(&ready_payload).unwrap();
        assert!(matches!(
            ready_msg,
            RemoteControlMessage::Event { event, .. } if matches!(*event, RemoteEvent::HostReady { .. })
        ));

        // Verify host status reports Web platform and 1 active connection.
        let live_status = env.host.status().await;

        let web_entry = live_status
            .paired_devices
            .iter()
            .find(|d| d.device_id == web_key.device_id())
            .expect("web device recorded");
        assert_eq!(web_entry.platform, RemoteDevicePlatform::Web);
        assert_eq!(web_entry.connection_path, RemoteConnectionPath::Lan);
        assert_eq!(web_entry.active_connections, 1);

        // Send Ping RPC and verify Ok response.
        let ping_req = RemoteControlMessage::Request {
            id: "wt-1".to_string(),
            command: Box::new(RemoteCommand::Ping),
        };

        for pkt in codec
            .encrypt_framed(
                FrameType::ControlJson,
                &serde_json::to_vec(&ping_req).unwrap(),
            )
            .unwrap()
        {
            wt_send_msg(&mut send, &pkt).await;
        }

        let resp_ct = wt_recv_msg(&mut recv).await;

        let DecodedTransportPacket::ControlJson(resp_payload) =
            codec.decrypt_packet_at_ms(&resp_ct, 200).unwrap()
        else {
            panic!("expected ControlJson Ping response");
        };

        let resp_msg: RemoteControlMessage = serde_json::from_slice(&resp_payload).unwrap();

        assert!(matches!(
            resp_msg,
            RemoteControlMessage::Response {
                id,
                result: RemoteResponseResult::Ok { .. }
            } if id == "wt-1"
        ));
    }

    env.host.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconcile_transports_preserves_and_cleanly_rebinds_configured_lan_port() {
    let env = TestRemoteHost::start().await;
    let port_a = free_loopback_port();
    let port_b = free_loopback_port();

    let status = env
        .host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("Rebind Mac".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(port_a),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    let assert_bound = |port: Option<u16>| {
        assert_eq!(env.host.bound_lan_addr().map(|a| a.port()), port);
        assert_eq!(env.host.bound_lan_wt_addr().map(|a| a.port()), port);
    };
    assert_eq!(status.lan_port, port_a);
    assert_bound(Some(port_a));

    // Unrelated config updates must not tear down or shift the bound LAN TCP/UDP port.
    for i in 0..5 {
        let updated = env
            .host
            .update_config(RemoteHostConfigUpdate {
                device_name: Some(format!("Rebind Mac {i}")),
                web_app_url: FieldUpdate::Set(format!("https://example.test/{i}")),
                ..RemoteHostConfigUpdate::default()
            })
            .await
            .unwrap();
        assert_eq!(updated.lan_port, port_a);
        assert_bound(Some(port_a));
    }

    // Rapidly toggling LAN off/on must cleanly await TCP & WebTransport teardown before rebinding.
    for _ in 0..5 {
        for enabled in [false, true] {
            env.host
                .update_config(RemoteHostConfigUpdate {
                    lan_enabled: Some(enabled),
                    ..RemoteHostConfigUpdate::default()
                })
                .await
                .unwrap();

            assert_bound(enabled.then_some(port_a));
        }
    }

    // Switching ports and immediately switching back must rebind port_a cleanly.
    for port in [port_b, port_a] {
        env.host
            .update_config(RemoteHostConfigUpdate {
                lan_port: Some(port),
                ..RemoteHostConfigUpdate::default()
            })
            .await
            .unwrap();

        assert_bound(Some(port));
    }

    env.host.shutdown();
}

#[tokio::test]
async fn dual_relay_host_and_client_failover_when_primary_shuts_down() {
    const ACCESS_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    let keys_json = format!(r#"{{"alice":"{}"}}"#, sha256_hex(ACCESS_KEY.as_bytes()));

    let start_relay = || {
        let keys = keys_json.clone();

        async move {
            RelayServer::bind(RelayServerConfig {
                bind_addr: "127.0.0.1:0".parse().unwrap(),
                access_keys: AccessKeysSource::InlineJson(keys),
                ticket_secret: None,
                cors_origins: Some("https://nmd.f32.io".to_string()),
                trusted_proxies: RelayServerConfig::default_trusted_proxies(),
                bindings_path: None,
                accept_timeout: Duration::from_secs(5),
                webtransport: None,
            })
            .await
            .unwrap()
        }
    };
    let primary_relay = start_relay().await;

    let fallback_relay = start_relay().await;
    let primary_url = format!("http://{}", primary_relay.local_addr());
    let fallback_url = format!("http://{}", fallback_relay.local_addr());

    let env = TestRemoteHost::start().await;

    env.host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("Dual Relay Host".to_string()),
            lan_enabled: Some(false),
            lan_announce: Some(false),
            relay_url: FieldUpdate::Set(primary_url.clone()),
            relay_fallback_url: FieldUpdate::Set(fallback_url.clone()),
            relay_access_key: FieldUpdate::Set(ACCESS_KEY.to_string()),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    // Wait for both primary and fallback control sockets to connect.
    timeout(Duration::from_secs(5), async {
        loop {
            let st = env.host.status().await;

            if st.relay.status == RemoteRelayStatus::Connected
                && st.relay.fallback_status == RemoteRelayStatus::Connected
            {
                break;
            }

            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("both relays reached Connected");

    let pairing = env.host.start_pairing().await.unwrap();
    assert!(pairing.pairing_uri.contains("&rf="));

    let (client_key, identity, client_store, paired_record) = env
        .pair_client([0x77u8; 32], "Dual Relay Client", &pairing.pairing_uri)
        .await;

    assert_eq!(
        paired_record
            .relay
            .as_ref()
            .map(|r| r.all_urls())
            .unwrap_or_default(),
        vec![primary_url.as_str(), fallback_url.as_str()]
    );

    // Shut down primary relay before connecting persistent client -> client fails over to fallback.
    primary_relay.shutdown().await;

    let (client, mut events_rx) = TestRemoteHost::spawn_client(
        &paired_record,
        client_key,
        identity,
        client_store,
        NetworkPreference::RelayOnly,
    );

    wait_client_state(
        &mut events_rx,
        |st| {
            matches!(st, HostConnectionState::Online { path } if *path == RemoteConnectionPath::Relay)
        },
        "client failed over to fallback relay",
    )
    .await;

    let info: RemoteHostInfo =
        serde_json::from_value(client.request(RemoteCommand::HostInfo).await.unwrap()).unwrap();
    assert_eq!(info.host_name, "Dual Relay Host");
    drop(client);
    env.host.shutdown();
    fallback_relay.shutdown().await;
}

#[tokio::test]
async fn end_to_end_v3_bots_list_open_home_chat_pause_and_hot_toggle() {
    use nmd_bot::{BotRuntimeService, BotServiceConfig, CreateBotInput};
    use nmd_remote_core::protocol::{RemoteBotSummary, RemoteChatSummary};

    let env = TestRemoteHost::start().await;
    let regular_chat = env
        .seed_workspace_and_chat("ws-regular", "Main Repo", "Regular Chat")
        .await;
    let provider_id = regular_chat.provider_id.clone().unwrap();

    let port = free_loopback_port();

    env.host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("Bot Loopback Mac".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(port),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    let pairing = env.host.start_pairing().await.unwrap();
    let (client_key, identity, client_store, paired_record) = env
        .pair_client([0x88u8; 32], "Bot iPhone", &pairing.pairing_uri)
        .await;

    let (client, mut events_rx) = TestRemoteHost::spawn_client(
        &paired_record,
        client_key,
        identity,
        client_store,
        NetworkPreference::LanOnly,
    );

    wait_client_state(
        &mut events_rx,
        |st| {
            matches!(st, HostConnectionState::Online { path } if *path == RemoteConnectionPath::Lan)
        },
        "client reached online",
    )
    .await;

    // Before attaching BotRuntimeService, bots_enabled is false.
    let info_before: RemoteHostInfo =
        serde_json::from_value(client.request(RemoteCommand::HostInfo).await.unwrap()).unwrap();
    assert!(!info_before.bots_enabled);
    assert!(info_before.bots.is_empty());

    // Start BotRuntimeService and create a Bot, then attach it to RemoteHostService.
    let bot_service = BotRuntimeService::start(BotServiceConfig {
        db: env.db.clone(),
        chat_runtime: Arc::clone(&env.runtime),
        bots_root: env.dir.path().join("bots"),
    })
    .await
    .unwrap();

    let created_bot = bot_service
        .create_bot(CreateBotInput {
            name: "Ops Assistant".to_string(),
            description: Some("Watches CI and daily builds".to_string()),
            provider_id,
            model_override: None,
            thought_level_override: None,
            permission_mode: None,
            avatar_emoji: Some("🤖".to_string()),
            avatar_color: Some("#2f75c3".to_string()),
        })
        .await
        .unwrap();
    let bot_id = created_bot.bot.id.clone();

    env.host.set_bot_service(Some(bot_service.clone()));

    // Connected client receives BotsChanged with bots_enabled: true.
    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(ClientHostEvent::RemoteEvent { event, .. }) = events_rx.recv().await
                && let RemoteEvent::BotsChanged {
                    bots_enabled: true,
                    bots,
                } = event.as_ref()
                && bots.iter().any(|b| b.bot_id == bot_id)
            {
                break;
            }
        }
    })
    .await
    .expect("received BotsChanged after enabling Bot service");

    // BotList RPC returns the created Bot.
    let listed: Vec<RemoteBotSummary> =
        serde_json::from_value(client.request(RemoteCommand::BotList).await.unwrap()).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].bot_id, bot_id);
    assert_eq!(listed[0].name, "Ops Assistant");
    assert_eq!(listed[0].avatar_emoji.as_deref(), Some("🤖"));
    assert!(!listed[0].paused);

    // BotOpenHomeChat creates the Home chat and returns its summary.
    let home_chat: RemoteChatSummary = serde_json::from_value(
        client
            .request(RemoteCommand::BotOpenHomeChat {
                bot_id: bot_id.clone(),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(home_chat.bot_id.as_ref(), Some(&bot_id));

    // Opening again returns the same Home chat idempotently.
    let home_chat_again: RemoteChatSummary = serde_json::from_value(
        client
            .request(RemoteCommand::BotOpenHomeChat {
                bot_id: bot_id.clone(),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(home_chat_again.chat_id, home_chat.chat_id);

    // Bot Home chat must not leak into standard HostInfo.chats.
    let info_after: RemoteHostInfo =
        serde_json::from_value(client.request(RemoteCommand::HostInfo).await.unwrap()).unwrap();

    assert!(info_after.bots_enabled);
    assert_eq!(info_after.bots.len(), 1);
    assert_eq!(
        info_after.bots[0].home_chat_id.as_ref(),
        Some(&home_chat.chat_id)
    );
    assert!(info_after.chats.iter().all(|c| c.bot_id.is_none()));
    assert!(
        info_after
            .chats
            .iter()
            .any(|c| c.chat_id == regular_chat.chat_id)
    );

    // BotSetPaused pauses the Bot and returns the updated summary.
    let paused_summary: RemoteBotSummary = serde_json::from_value(
        client
            .request(RemoteCommand::BotSetPaused {
                bot_id: bot_id.clone(),
                paused: true,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(paused_summary.paused);

    // Detaching BotRuntimeService broadcasts BotsChanged with bots_enabled: false.
    env.host.set_bot_service(None);

    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(ClientHostEvent::RemoteEvent { event, .. }) = events_rx.recv().await
                && let RemoteEvent::BotsChanged {
                    bots_enabled: false,
                    bots,
                } = event.as_ref()
                && bots.is_empty()
            {
                break;
            }
        }
    })
    .await
    .expect("received BotsChanged after disabling Bot service");

    drop(client);
    env.host.shutdown();
    bot_service.shutdown().await;
}

#[tokio::test]
async fn end_to_end_v3_bot_detail_items_and_automations_rpcs() {
    use nmd_bot::{
        AutomationSchedulerConfig, AutomationSchedulerService, BotRuntimeService, BotServiceConfig,
        CreateBotAutomationRequest, CreateBotInput, CreateBotItemRequest,
    };
    use nmd_protocol::bot::{
        BotActorType, BotAutomationSchedule, BotAutomationTargetMode, BotItemQuestion,
        BotItemStatus,
    };
    use nmd_remote_core::protocol::{
        RemoteBotAutomationRunSummary, RemoteBotAutomationSummary, RemoteBotDetailPayload,
        RemoteBotItemSummary,
    };

    let env = TestRemoteHost::start().await;
    let regular_chat = env
        .seed_workspace_and_chat("ws-p2", "P2 Repo", "P2 Chat")
        .await;
    let provider_id = regular_chat.provider_id.clone().unwrap();

    let port = free_loopback_port();

    env.host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("Bot P2 Mac".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(port),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    let bot_service = BotRuntimeService::start(BotServiceConfig {
        db: env.db.clone(),
        chat_runtime: Arc::clone(&env.runtime),
        bots_root: env.dir.path().join("bots"),
    })
    .await
    .unwrap();

    let scheduler = AutomationSchedulerService::start(AutomationSchedulerConfig::new(
        env.db.clone(),
        Arc::clone(&env.runtime),
        bot_service.clone(),
    ))
    .await
    .unwrap();

    env.host
        .set_bot_services(Some(bot_service.clone()), Some(scheduler.clone()));

    let created_bot = bot_service
        .create_bot(CreateBotInput {
            name: "Release Bot".to_string(),
            description: Some("Manages release checks".to_string()),
            provider_id,
            model_override: None,
            thought_level_override: None,
            permission_mode: None,
            avatar_emoji: Some("🚀".to_string()),
            avatar_color: Some("#2f75c3".to_string()),
        })
        .await
        .unwrap();
    let bot_id = created_bot.bot.id.clone();

    let created_item = bot_service
        .create_item(CreateBotItemRequest {
            bot_id: bot_id.clone(),
            origin_chat_id: None,
            title: "Approve v3.1 release".to_string(),
            description: "All CI checks passed".to_string(),
            done_means: "Release tag published".to_string(),
            status: BotItemStatus::NeedsYou,
            wait_note: None,
            question: Some(BotItemQuestion {
                ask: "Ready to ship v3.1?".to_string(),
                options: vec!["Ship it".to_string(), "Hold".to_string()],
                answered_text: None,
                answered_at_ms: None,
            }),
            links: Vec::new(),
            actor_type: BotActorType::Bot,
        })
        .await
        .unwrap();

    let created_auto = bot_service
        .create_automation(CreateBotAutomationRequest {
            bot_id: bot_id.clone(),
            name: "Morning CI Check".to_string(),
            prompt: "Summarize overnight CI status".to_string(),
            schedule: BotAutomationSchedule::Daily { hour: 9, minute: 0 },
            timezone: Some("UTC".to_string()),
            target_mode: BotAutomationTargetMode::HomeChat,
            precheck: None,
            pipeline: None,
            enabled: true,
            missed_run_grace_ms: None,
        })
        .await
        .unwrap();

    let pairing = env.host.start_pairing().await.unwrap();
    let (client_key, identity, client_store, paired_record) = env
        .pair_client([0x99u8; 32], "Bot P2 iPhone", &pairing.pairing_uri)
        .await;

    let (client, mut events_rx) = TestRemoteHost::spawn_client(
        &paired_record,
        client_key,
        identity,
        client_store,
        NetworkPreference::LanOnly,
    );

    wait_client_state(
        &mut events_rx,
        |st| {
            matches!(st, HostConnectionState::Online { path } if *path == RemoteConnectionPath::Lan)
        },
        "client reached online",
    )
    .await;

    // BotGetDetail returns Bot summary, NeedsYou item, and automation in one RPC.
    let detail: RemoteBotDetailPayload = serde_json::from_value(
        client
            .request(RemoteCommand::BotGetDetail {
                bot_id: bot_id.clone(),
            })
            .await
            .unwrap(),
    )
    .unwrap();

    assert_eq!(detail.bot.bot_id, bot_id);
    assert_eq!(detail.bot.needs_you_count, 1);
    assert_eq!(detail.items.len(), 1);
    assert_eq!(detail.items[0].item_id, created_item.id);
    assert_eq!(detail.items[0].status, BotItemStatus::NeedsYou);
    assert_eq!(detail.automations.len(), 1);
    assert_eq!(detail.automations[0].automation_id, created_auto.id);
    assert!(detail.automations[0].enabled);

    // BotAnswerItem records the owner's answer and clears NeedsYou status.
    let answered: RemoteBotItemSummary = serde_json::from_value(
        client
            .request(RemoteCommand::BotAnswerItem {
                item_id: created_item.id.clone(),
                answer_text: "Ship it".to_string(),
                expected_version: Some(created_item.version),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_ne!(answered.status, BotItemStatus::NeedsYou);
    assert_eq!(
        answered
            .question
            .as_ref()
            .and_then(|q| q.answered_text.as_deref()),
        Some("Ship it")
    );

    // BotUpdateItemStatus marks the item Done.
    let done_item: RemoteBotItemSummary = serde_json::from_value(
        client
            .request(RemoteCommand::BotUpdateItemStatus {
                item_id: created_item.id.clone(),
                status: BotItemStatus::Done,
                expected_version: Some(answered.version),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(done_item.status, BotItemStatus::Done);

    // BotSetAutomationEnabled toggles enabled state.
    let disabled_auto: RemoteBotAutomationSummary = serde_json::from_value(
        client
            .request(RemoteCommand::BotSetAutomationEnabled {
                automation_id: created_auto.id.clone(),
                enabled: false,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(!disabled_auto.enabled);

    // BotRunAutomationNow launches an immediate manual run.
    let run: RemoteBotAutomationRunSummary = serde_json::from_value(
        client
            .request(RemoteCommand::BotRunAutomationNow {
                automation_id: created_auto.id.clone(),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(run.automation_id, created_auto.id);
    assert_eq!(run.bot_id, bot_id);

    drop(client);
    env.host.shutdown();
    scheduler.shutdown().await;
    bot_service.shutdown().await;
}

#[tokio::test]
async fn live_device_scopes_enforce_read_only_without_reconnecting() {
    let env = TestRemoteHost::start().await;

    env.host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("Scope Host".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(free_loopback_port()),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    let active_pairing = env.host.start_pairing().await.unwrap();
    let client_dir = tempdir().unwrap();
    let secrets =
        ClientSecretStore::open_with_key(client_dir.path().to_path_buf(), [0x44u8; 32]).unwrap();
    let store = Arc::new(PairedHostStore::open(secrets).unwrap());
    let client_key = store.load_or_create_device_key().unwrap();
    let client_device_id = client_key.device_id();

    let identity = ClientIdentityMeta {
        device_name: "MacBook Pro".to_string(),
        platform: RemoteDevicePlatform::Macos,
        app_version: "3.9.0-test".to_string(),
    };

    let paired = pair_with_uri(&client_key, &identity, &active_pairing.pairing_uri)
        .await
        .unwrap();
    store.upsert(paired.clone()).unwrap();

    let (events_tx, mut events_rx) = broadcast::channel(64);

    let client = RemoteHostClient::spawn(
        paired.host_id.clone(),
        client_key,
        identity,
        Arc::clone(&store),
        NetworkPreference::LanOnly,
        events_tx,
    );

    wait_client_state(
        &mut events_rx,
        |st| matches!(st, HostConnectionState::Online { path } if *path == RemoteConnectionPath::Lan),
        "client did not come online over LAN",
    )
    .await;

    // Default personal scopes permit mutations such as HostRename.
    let renamed = client
        .request(RemoteCommand::HostRename {
            name: "Renamed Once".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(renamed["hostName"], "Renamed Once");

    // Switching the paired device to read-only takes effect immediately on the open channel.
    assert!(
        env.host
            .set_device_scopes(&client_device_id, RemoteCapabilityScopes::read_only())
            .await
            .unwrap()
    );

    let err = client
        .request(RemoteCommand::HostRename {
            name: "Should Be Blocked".to_string(),
        })
        .await
        .unwrap_err();

    assert!(
        matches!(err, RemoteTransportError::Rpc(ref rpc) if rpc.code == RemoteErrorCode::Forbidden),
        "expected Forbidden RPC error, got {err:?}"
    );

    // Read-only commands continue succeeding on the same channel.
    let ping = client.request(RemoteCommand::Ping).await.unwrap();
    assert_eq!(ping["ok"], true);
    let info: RemoteHostInfo =
        serde_json::from_value(client.request(RemoteCommand::HostInfo).await.unwrap()).unwrap();
    assert_eq!(info.host_name, "Renamed Once");

    // Restoring personal scopes immediately re-enables mutations.
    assert!(
        env.host
            .set_device_scopes(
                &client_device_id,
                RemoteCapabilityScopes::personal_default()
            )
            .await
            .unwrap()
    );

    let renamed_again = client
        .request(RemoteCommand::HostRename {
            name: "Renamed Twice".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(renamed_again["hostName"], "Renamed Twice");

    drop(client);
    env.host.shutdown();
}

#[tokio::test]
async fn sqlite_paired_peer_store_shares_canonical_host_identity_and_persists_records() {
    let env = TestRemoteHost::start().await;
    let host_key = env.host.device_key();

    let store = Arc::new(
        PairedHostStore::open_sqlite(
            env.db.clone(),
            Arc::clone(env.runtime.cipher()),
            host_key.clone(),
        )
        .await
        .unwrap(),
    );

    assert_eq!(
        store.load_or_create_device_key().unwrap().device_id(),
        env.host.host_id()
    );

    let peer_key = DeviceKey::generate().unwrap();

    let record = PairedHostRecord {
        host_id: peer_key.device_id(),
        host_public_key_b64: peer_key.public_key_b64(),
        host_name: "Office Desktop".to_string(),
        platform: RemoteDevicePlatform::Windows,
        app_version: "3.9.0".to_string(),
        lan_addresses: vec!["10.0.0.12:47470".to_string()],
        lan_wt_cert_hashes: Vec::new(),
        lan_wss_urls: vec!["wss://office.lan/v3".to_string()],
        relay: Some(RemoteRelayHint {
            url: "https://relay.example.com".to_string(),
            access_key: "super-secret-key".to_string(),
            fallback_urls: vec!["https://relay-fb.example.com".to_string()],
        }),
        paired_at_ms: 1000,
        last_connected_at_ms: 1000,
        last_sent_hello_ms: 1000,
    };

    store.upsert_async(record.clone()).await.unwrap();
    let next_hello = store
        .allocate_hello_ms_async(record.host_id.clone(), 900)
        .await
        .unwrap();
    assert_eq!(next_hello, 1001);

    // Reopening from SQLite decrypts relay access key and preserves monotonic hello_ms.
    let reopened =
        PairedHostStore::open_sqlite(env.db.clone(), Arc::clone(env.runtime.cipher()), host_key)
            .await
            .unwrap();
    let loaded = reopened
        .get(&record.host_id)
        .expect("reloaded outbound peer");

    assert_eq!(loaded.host_name, "Office Desktop");
    assert_eq!(loaded.last_sent_hello_ms, 1001);
    assert_eq!(loaded.lan_wss_urls, vec!["wss://office.lan/v3"]);
    assert_eq!(
        loaded.relay.as_ref().map(|r| r.access_key.as_str()),
        Some("super-secret-key")
    );

    env.host.shutdown();
}

#[test]
fn multiplexed_stream_codec_roundtrips_nonzero_streams_and_rejects_mismatched_streams() {
    let client_key = DeviceKey::generate().unwrap();
    let host_key = DeviceKey::generate().unwrap();
    let offer = Preface::channel_offer().encode();
    let prologue = build_noise_prologue(PrefaceType::Channel, &offer).unwrap();

    let mut initiator =
        NoiseHandshake::initiator_ik(&client_key, host_key.public_bytes(), &prologue).unwrap();
    let mut responder = NoiseHandshake::responder_ik(&host_key, &prologue).unwrap();
    let msg1 = initiator.write_message(b"{}").unwrap();
    let _ = responder.read_message(&msg1).unwrap();
    let msg2 = responder.write_message(b"{}").unwrap();
    let _ = initiator.read_message(&msg2).unwrap();

    let mut tx = EncryptedFrameCodec::new(initiator.into_transport().unwrap());
    let mut rx = EncryptedFrameCodec::new(responder.into_transport().unwrap());

    // Stream frame types are rejected on stream 0, and control frames are rejected on stream > 0.
    assert!(tx.encrypt_framed(FrameType::StreamData, b"bad").is_err());
    assert!(
        tx.encrypt_stream_framed(0, FrameType::StreamData, b"bad")
            .is_err()
    );
    assert!(
        tx.encrypt_stream_framed(1, FrameType::ControlJson, b"{}")
            .is_err()
    );

    // Multiplexed stream frames on stream 1 round-trip cleanly alongside control frames on stream 0.
    let data_pkts = tx
        .encrypt_stream_framed(1, FrameType::StreamData, b"chunk-payload")
        .unwrap();

    let win_pkts = tx
        .encrypt_stream_framed(
            1,
            FrameType::StreamWindowUpdate,
            &encode_stream_window_update(32_768),
        )
        .unwrap();

    let ctrl_pkts = tx
        .encrypt_stream_framed(1, FrameType::StreamControl, br#"{"cols":120,"rows":40}"#)
        .unwrap();

    let close_raw = StreamClosePayload {
        code: STREAM_CLOSE_OK,
        reason: "done".to_string(),
    }
    .encode()
    .unwrap();

    let close_pkts = tx
        .encrypt_stream_framed(1, FrameType::StreamClose, &close_raw)
        .unwrap();

    assert_eq!(
        rx.decrypt_packet_at_ms(&data_pkts[0], 10).unwrap(),
        DecodedTransportPacket::StreamData {
            stream: 1,
            bytes: b"chunk-payload".to_vec(),
        }
    );
    assert_eq!(
        rx.decrypt_packet_at_ms(&win_pkts[0], 11).unwrap(),
        DecodedTransportPacket::StreamWindowUpdate {
            stream: 1,
            credit_bytes: 32_768,
        }
    );
    assert_eq!(
        rx.decrypt_packet_at_ms(&ctrl_pkts[0], 12).unwrap(),
        DecodedTransportPacket::StreamControl {
            stream: 1,
            bytes: br#"{"cols":120,"rows":40}"#.to_vec(),
        }
    );
    assert_eq!(
        rx.decrypt_packet_at_ms(&close_pkts[0], 13).unwrap(),
        DecodedTransportPacket::StreamClose {
            stream: 1,
            code: STREAM_CLOSE_OK,
            reason: "done".to_string(),
        }
    );
}

#[tokio::test]
async fn mutual_pairing_enables_bidirectional_control_and_kill_switch() {
    use nmd_remote::pair_mutual_with_uri;
    use nmd_remote_core::protocol::RemotePairingMode;

    let env_a = TestRemoteHost::start().await;
    let env_b = TestRemoteHost::start().await;

    let port_a = free_loopback_port();
    let port_b = free_loopback_port();

    env_a
        .host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("Studio Mac".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(port_a),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    env_b
        .host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("Office Mac".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(port_b),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    let key_a = env_a.host.device_key();
    let key_b = env_b.host.device_key();
    let id_a = env_a.host.host_id();
    let id_b = env_b.host.host_id();

    let store_a = Arc::new(
        PairedHostStore::open_sqlite(
            env_a.db.clone(),
            Arc::clone(env_a.runtime.cipher()),
            key_a.clone(),
        )
        .await
        .unwrap(),
    );

    let store_b = Arc::new(
        PairedHostStore::open_sqlite(
            env_b.db.clone(),
            Arc::clone(env_b.runtime.cipher()),
            key_b.clone(),
        )
        .await
        .unwrap(),
    );

    let meta_a = ClientIdentityMeta {
        device_name: "Studio Mac".to_string(),
        platform: RemoteDevicePlatform::Macos,
        app_version: "3.9.0-test".to_string(),
    };

    let meta_b = ClientIdentityMeta {
        device_name: "Office Mac".to_string(),
        platform: RemoteDevicePlatform::Macos,
        app_version: "3.9.0-test".to_string(),
    };

    // Mutual pairing completes directly without secondary confirmation and persists both sides.
    let mut mutual_rx_a = env_a.host.subscribe_mutual_peers();

    let mutual_pairing = env_a
        .host
        .start_pairing_with_mode(RemotePairingMode::Mutual)
        .await
        .unwrap();
    assert_eq!(mutual_pairing.mode, RemotePairingMode::Mutual);

    let offer_b = env_b.host.build_host_offer().await;

    let outcome = pair_mutual_with_uri(&key_b, &meta_b, Some(offer_b), &mutual_pairing.pairing_uri)
        .await
        .unwrap();

    assert!(outcome.mutual_accepted);
    assert_eq!(outcome.outbound_host.host_id, id_a);

    // Host A broadcast the new mutual outbound peer and atomically persisted both inbound & outbound rows.
    let notified_peer = timeout(Duration::from_secs(3), mutual_rx_a.recv())
        .await
        .expect("mutual peer broadcast received")
        .unwrap();
    assert_eq!(notified_peer, id_b);

    store_a.reload_from_sqlite_async().await.unwrap();
    let peer_b_on_a = store_a
        .get(&id_b)
        .expect("Host B persisted as outbound peer on A");
    assert_eq!(peer_b_on_a.host_name, "Office Mac");

    // Host B persists both outbound record (A) and inbound paired device (A).
    store_b
        .upsert_async(outcome.outbound_host.clone())
        .await
        .unwrap();

    env_b
        .host
        .register_mutual_inbound_peer(
            &outcome.host_public_key,
            &outcome.host_hello,
            outcome.outbound_host.paired_at_ms,
        )
        .await
        .unwrap();

    // 3. Bidirectional control: B -> A AND A -> B both connect and execute RPCs!
    let inbound_rx_a = env_a.host.subscribe_inbound_connections();

    let (client_b_to_a, mut events_b_to_a) = TestRemoteHost::spawn_client(
        &outcome.outbound_host,
        key_b.clone(),
        meta_b.clone(),
        Arc::clone(&store_b),
        NetworkPreference::LanOnly,
    );

    wait_client_state(
        &mut events_b_to_a,
        |st| matches!(st, HostConnectionState::Online { path } if *path == RemoteConnectionPath::Lan),
        "B -> A online over LAN",
    )
    .await;

    let renamed_a = client_b_to_a
        .request(RemoteCommand::HostRename {
            name: "Studio Mac (Controlled by B)".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(renamed_a["hostName"], "Studio Mac (Controlled by B)");

    let (client_a_to_b, mut events_a_to_b) = TestRemoteHost::spawn_client(
        &peer_b_on_a,
        key_a.clone(),
        meta_a.clone(),
        Arc::clone(&store_a),
        NetworkPreference::LanOnly,
    );

    wait_client_state(
        &mut events_a_to_b,
        |st| matches!(st, HostConnectionState::Online { path } if *path == RemoteConnectionPath::Lan),
        "A -> B online over LAN",
    )
    .await;

    let renamed_b = client_a_to_b
        .request(RemoteCommand::HostRename {
            name: "Office Mac (Controlled by A)".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(renamed_b["hostName"], "Office Mac (Controlled by A)");

    // 4. Inbound connection tracking + Kill Switch disconnects all inbound clients without revoking.
    assert!(
        inbound_rx_a
            .borrow()
            .connected_devices
            .iter()
            .any(|dev| dev.device_id == id_b),
        "Host A inbound snapshot must list Host B"
    );

    let disconnected = env_a.host.disconnect_all_inbound();
    assert_eq!(disconnected, 1);
    assert!(
        inbound_rx_a.borrow().connected_devices.is_empty(),
        "Kill Switch must clear inbound snapshot immediately"
    );

    assert!(
        env_a
            .host
            .status()
            .await
            .paired_devices
            .iter()
            .any(|d| d.device_id == id_b),
        "Kill Switch must keep device paired without revoking"
    );

    drop(client_b_to_a);
    drop(client_a_to_b);
    env_a.host.shutdown();
    env_b.host.shutdown();
}

#[tokio::test]
async fn workspace_fs_sandbox_enforces_security_concurrency_and_scopes() {
    use std::fs;

    use nmd_platform::fs::create_symlink_file;
    use nmd_remote_core::protocol::{
        RemoteFileTransferDirection, RemoteFsEntryKind, RemoteFsListPayload,
        RemoteFsReadTextPayload, RemoteFsWriteTextResult,
    };

    let env = TestRemoteHost::start().await;
    let chat = env
        .seed_workspace_and_chat("ws-fs", "FS Repo", "Chat")
        .await;
    let ws_id = chat.workspace_id;
    let port = free_loopback_port();

    env.host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("FS Host".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(port),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    let pairing = env.host.start_pairing().await.unwrap();
    let (client_key, identity, client_store, paired_record) = env
        .pair_client([0x31u8; 32], "FS Client", &pairing.pairing_uri)
        .await;
    let client_device_id = client_key.device_id();

    let (client, mut events_rx) = TestRemoteHost::spawn_client(
        &paired_record,
        client_key,
        identity,
        client_store,
        NetworkPreference::LanOnly,
    );

    wait_client_state(
        &mut events_rx,
        |st| {
            matches!(st, HostConnectionState::Online { path } if *path == RemoteConnectionPath::Lan)
        },
        "fs client online",
    )
    .await;

    // 1. Create folder, write text file, list directory, read back, and test optimistic SHA-256 lock.
    client
        .request(RemoteCommand::FsMkdir {
            workspace_id: ws_id.clone(),
            relative_path: "src/sub".to_string(),
        })
        .await
        .unwrap();

    let written: RemoteFsWriteTextResult = serde_json::from_value(
        client
            .request(RemoteCommand::FsWriteText {
                workspace_id: ws_id.clone(),
                relative_path: "src/sub/hello.txt".to_string(),
                content: "hello v1\n".to_string(),
                expected_sha256: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(written.relative_path, "src/sub/hello.txt");
    assert_eq!(written.byte_length, 9);

    let listing: RemoteFsListPayload = serde_json::from_value(
        client
            .request(RemoteCommand::FsListDir {
                workspace_id: ws_id.clone(),
                relative_path: Some("src/sub".to_string()),
                show_hidden: Some(false),
                offset: None,
                limit: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(listing.entries.len(), 1);
    assert_eq!(listing.entries[0].kind, RemoteFsEntryKind::File);

    let read_back: RemoteFsReadTextPayload = serde_json::from_value(
        client
            .request(RemoteCommand::FsReadText {
                workspace_id: ws_id.clone(),
                relative_path: "src/sub/hello.txt".to_string(),
                max_bytes: None,
                offset_bytes: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(read_back.text, "hello v1\n");
    assert_eq!(read_back.sha256, written.sha256);

    // Mismatched expectedSha256 must fail with Conflict.
    let conflict = client
        .request(RemoteCommand::FsWriteText {
            workspace_id: ws_id.clone(),
            relative_path: "src/sub/hello.txt".to_string(),
            content: "stale overwrite".to_string(),
            expected_sha256: Some("0000000000000000".to_string()),
        })
        .await
        .unwrap_err();

    assert!(
        matches!(conflict, RemoteTransportError::Rpc(ref rpc) if rpc.code == RemoteErrorCode::Conflict),
        "expected Conflict on mismatched expectedSha256, got {conflict:?}"
    );

    // Matching expectedSha256 succeeds, then rename & delete permanently.
    client
        .request(RemoteCommand::FsWriteText {
            workspace_id: ws_id.clone(),
            relative_path: "src/sub/hello.txt".to_string(),
            content: "hello v2\n".to_string(),
            expected_sha256: Some(read_back.sha256),
        })
        .await
        .unwrap();

    client
        .request(RemoteCommand::FsRename {
            workspace_id: ws_id.clone(),
            from_path: "src/sub/hello.txt".to_string(),
            to_path: "src/sub/renamed.txt".to_string(),
        })
        .await
        .unwrap();

    // 2. Security checks: path traversal, symlink escape, binary text read, root deletion.
    let outside_dir = tempdir().unwrap();
    let outside_secret = outside_dir.path().join("secret.txt");
    fs::write(&outside_secret, "top secret").unwrap();
    let escape_link = env.dir.path().join("escape.txt");
    create_symlink_file(&outside_secret, &escape_link).unwrap();

    let traversal_err = client
        .request(RemoteCommand::FsReadText {
            workspace_id: ws_id.clone(),
            relative_path: "../outside.txt".to_string(),
            max_bytes: None,
            offset_bytes: None,
        })
        .await
        .unwrap_err();

    assert!(
        matches!(traversal_err, RemoteTransportError::Rpc(ref rpc) if rpc.code == RemoteErrorCode::Forbidden),
        "expected Forbidden on traversal, got {traversal_err:?}"
    );

    let symlink_read_err = client
        .request(RemoteCommand::FsReadText {
            workspace_id: ws_id.clone(),
            relative_path: "escape.txt".to_string(),
            max_bytes: None,
            offset_bytes: None,
        })
        .await
        .unwrap_err();

    assert!(
        matches!(symlink_read_err, RemoteTransportError::Rpc(ref rpc) if rpc.code == RemoteErrorCode::Forbidden),
        "expected Forbidden on symlink escape read, got {symlink_read_err:?}"
    );

    let symlink_dl_err = client
        .request(RemoteCommand::FileTransferOpen {
            workspace_id: ws_id.clone(),
            relative_path: "escape.txt".to_string(),
            direction: RemoteFileTransferDirection::Download,
            byte_length: None,
            expected_sha256: None,
        })
        .await
        .unwrap_err();

    assert!(
        matches!(symlink_dl_err, RemoteTransportError::Rpc(ref rpc) if rpc.code == RemoteErrorCode::Forbidden),
        "expected Forbidden on symlink escape download, got {symlink_dl_err:?}"
    );

    let root_delete_err = client
        .request(RemoteCommand::FsDelete {
            workspace_id: ws_id.clone(),
            relative_path: "".to_string(),
            permanent: Some(true),
        })
        .await
        .unwrap_err();

    assert!(
        matches!(root_delete_err, RemoteTransportError::Rpc(ref rpc) if rpc.code == RemoteErrorCode::Forbidden),
        "expected Forbidden on workspace root delete, got {root_delete_err:?}"
    );

    fs::write(env.dir.path().join("bin.dat"), [0u8, 1, 2, 255]).unwrap();

    let binary_err = client
        .request(RemoteCommand::FsReadText {
            workspace_id: ws_id.clone(),
            relative_path: "bin.dat".to_string(),
            max_bytes: None,
            offset_bytes: None,
        })
        .await
        .unwrap_err();

    assert!(
        matches!(binary_err, RemoteTransportError::Rpc(ref rpc) if rpc.code == RemoteErrorCode::BadRequest),
        "expected BadRequest on binary text read, got {binary_err:?}"
    );

    // 3. Downgrade device to read-only (no FS scopes): both FS read and write fail with Forbidden.
    env.host
        .set_device_scopes(&client_device_id, RemoteCapabilityScopes::read_only())
        .await
        .unwrap();

    let ro_write_err = client
        .request(RemoteCommand::FsWriteText {
            workspace_id: ws_id.clone(),
            relative_path: "src/sub/blocked.txt".to_string(),
            content: "blocked".to_string(),
            expected_sha256: None,
        })
        .await
        .unwrap_err();

    assert!(
        matches!(ro_write_err, RemoteTransportError::Rpc(ref rpc) if rpc.code == RemoteErrorCode::Forbidden),
        "expected Forbidden for read-only write, got {ro_write_err:?}"
    );

    let no_fs_read_err = client
        .request(RemoteCommand::FsReadText {
            workspace_id: ws_id.clone(),
            relative_path: "src/sub/renamed.txt".to_string(),
            max_bytes: None,
            offset_bytes: None,
        })
        .await
        .unwrap_err();

    assert!(
        matches!(no_fs_read_err, RemoteTransportError::Rpc(ref rpc) if rpc.code == RemoteErrorCode::Forbidden),
        "expected Forbidden without WorkspaceFsRead, got {no_fs_read_err:?}"
    );

    // Grant only WorkspaceFsRead: reads succeed while writes remain Forbidden.
    env.host
        .set_device_scopes(
            &client_device_id,
            RemoteCapabilityScopes::read_only().with(RemoteCapabilityScope::WorkspaceFsRead),
        )
        .await
        .unwrap();

    let ro_read_ok: RemoteFsReadTextPayload = serde_json::from_value(
        client
            .request(RemoteCommand::FsReadText {
                workspace_id: ws_id.clone(),
                relative_path: "src/sub/renamed.txt".to_string(),
                max_bytes: None,
                offset_bytes: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ro_read_ok.text, "hello v2\n");

    let fs_ro_write_err = client
        .request(RemoteCommand::FsWriteText {
            workspace_id: ws_id.clone(),
            relative_path: "src/sub/blocked.txt".to_string(),
            content: "blocked".to_string(),
            expected_sha256: None,
        })
        .await
        .unwrap_err();

    assert!(
        matches!(fs_ro_write_err, RemoteTransportError::Rpc(ref rpc) if rpc.code == RemoteErrorCode::Forbidden),
        "expected Forbidden for fs-read-only write, got {fs_ro_write_err:?}"
    );

    // Restore scopes and verify permanent delete cleans up file.
    env.host
        .set_device_scopes(
            &client_device_id,
            RemoteCapabilityScopes::personal_default(),
        )
        .await
        .unwrap();

    client
        .request(RemoteCommand::FsDelete {
            workspace_id: ws_id,
            relative_path: "src/sub/renamed.txt".to_string(),
            permanent: Some(true),
        })
        .await
        .unwrap();

    assert!(!env.dir.path().join("src/sub/renamed.txt").exists());

    drop(client);
    env.host.shutdown();
}

#[tokio::test]
async fn multiplexed_file_transfer_streams_multi_window_payload_with_sha256_and_cancel() {
    use std::fs;

    use tokio::sync::watch;

    let env = TestRemoteHost::start().await;
    let chat = env
        .seed_workspace_and_chat("ws-xfer", "Transfer Repo", "Chat")
        .await;
    let ws_id = chat.workspace_id;
    let port = free_loopback_port();

    env.host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("Transfer Host".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(port),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    let pairing = env.host.start_pairing().await.unwrap();
    let (client_key, identity, client_store, paired_record) = env
        .pair_client([0x32u8; 32], "Transfer Client", &pairing.pairing_uri)
        .await;

    let (client, mut events_rx) = TestRemoteHost::spawn_client(
        &paired_record,
        client_key,
        identity,
        client_store,
        NetworkPreference::LanOnly,
    );

    wait_client_state(
        &mut events_rx,
        |st| {
            matches!(st, HostConnectionState::Online { path } if *path == RemoteConnectionPath::Lan)
        },
        "transfer client online",
    )
    .await;

    // 3.5 MiB payload crosses multiple 1 MiB credit windows to exercise StreamWindowUpdate refills.
    let local_dir = tempdir().unwrap();
    let src_file = local_dir.path().join("payload.bin");
    let payload: Vec<u8> = (0..3_500_000usize)
        .map(|i| ((i * 31 + 17) & 0xff) as u8)
        .collect();
    fs::write(&src_file, &payload).unwrap();

    let upload = client
        .upload_workspace_file(
            ws_id.clone(),
            "artifacts/payload.bin".to_string(),
            src_file.clone(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(upload.byte_length, payload.len() as u64);
    assert_eq!(upload.relative_path, "artifacts/payload.bin");

    let remote_saved = fs::read(env.dir.path().join("artifacts/payload.bin")).unwrap();
    assert_eq!(remote_saved, payload);

    // Control RPCs continue succeeding immediately after bulk streaming.
    let ping = client.request(RemoteCommand::Ping).await.unwrap();
    assert_eq!(ping["ok"], true);

    // Stream the 3.5 MiB file back down and confirm exact bytes and SHA-256.
    let dest_file = local_dir.path().join("downloaded.bin");

    let download = client
        .download_workspace_file(
            ws_id.clone(),
            "artifacts/payload.bin".to_string(),
            dest_file.clone(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(download.byte_length, payload.len() as u64);
    assert_eq!(download.sha256, upload.sha256);
    assert_eq!(fs::read(&dest_file).unwrap(), payload);

    // Pre-cancelled download aborts cleanly without creating the destination file.
    let (cancel_tx, cancel_rx) = watch::channel(true);
    let _ = cancel_tx;
    let cancelled_dest = local_dir.path().join("cancelled.bin");

    let cancel_err = client
        .download_workspace_file(
            ws_id,
            "artifacts/payload.bin".to_string(),
            cancelled_dest.clone(),
            Some(cancel_rx),
        )
        .await
        .unwrap_err();

    assert!(
        matches!(cancel_err, RemoteTransportError::ChannelClosed(_)),
        "expected cancelled download error, got {cancel_err:?}"
    );
    assert!(!cancelled_dest.exists());

    drop(client);
    env.host.shutdown();
}

#[tokio::test]
async fn workspace_git_status_diff_stage_commit_and_checkout() {
    use std::fs;
    use std::process::Command as StdCommand;

    use nmd_remote_core::protocol::{
        RemoteGitActionKind, RemoteGitActionResult, RemoteGitBranchesPayload, RemoteGitDiffPayload,
        RemoteGitStatusPayload,
    };

    let env = TestRemoteHost::start().await;
    let repo_dir = env.dir.path().join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    let root = repo_dir.as_path();

    let run_std_git = |args: &[&str]| {
        let status = StdCommand::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .expect("git binary available");
        assert!(status.success(), "git {args:?} failed");
    };

    run_std_git(&["init", "-b", "main"]);
    run_std_git(&["config", "user.email", "test@niumadev.local"]);
    run_std_git(&["config", "user.name", "NiuMaDev Test"]);
    fs::write(root.join("README.md"), "initial line\n").unwrap();
    run_std_git(&["add", "README.md"]);
    run_std_git(&["commit", "-m", "initial commit"]);

    let chat = env
        .seed_workspace_at_path_and_chat("ws-git", "Git Repo", root, "Chat")
        .await;
    let ws_id = chat.workspace_id;
    let port = free_loopback_port();

    env.host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("Git Host".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(port),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    let pairing = env.host.start_pairing().await.unwrap();
    let (client_key, identity, client_store, paired_record) = env
        .pair_client([0x33u8; 32], "Git Client", &pairing.pairing_uri)
        .await;

    let (client, mut events_rx) = TestRemoteHost::spawn_client(
        &paired_record,
        client_key,
        identity,
        client_store,
        NetworkPreference::LanOnly,
    );

    wait_client_state(
        &mut events_rx,
        |st| {
            matches!(st, HostConnectionState::Online { path } if *path == RemoteConnectionPath::Lan)
        },
        "git client online",
    )
    .await;

    // 1. HostInfo now reports live git_branch instead of None.
    let info: RemoteHostInfo =
        serde_json::from_value(client.request(RemoteCommand::HostInfo).await.unwrap()).unwrap();

    let ws_summary = info
        .workspaces
        .iter()
        .find(|w| w.id == ws_id)
        .expect("git workspace summary");
    assert_eq!(ws_summary.git_branch.as_deref(), Some("main"));

    // 2. Modify file -> status + diff + stage + commit.
    fs::write(root.join("README.md"), "initial line\nsecond line\n").unwrap();

    let status: RemoteGitStatusPayload = serde_json::from_value(
        client
            .request(RemoteCommand::WorkspaceGitStatus {
                workspace_id: ws_id.clone(),
                limit: None,
                include_numstat: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();

    assert!(status.is_repo);
    assert_eq!(status.branch.as_deref(), Some("main"));
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].path, "README.md");
    assert!(status.files[0].unstaged);

    let diff: RemoteGitDiffPayload = serde_json::from_value(
        client
            .request(RemoteCommand::WorkspaceGitDiff {
                workspace_id: ws_id.clone(),
                path: Some("README.md".to_string()),
                staged: Some(false),
                max_bytes: None,
                offset_bytes: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(diff.diff.contains("+second line"));

    let stage_res: RemoteGitActionResult = serde_json::from_value(
        client
            .request(RemoteCommand::WorkspaceGitAction {
                workspace_id: ws_id.clone(),
                action: RemoteGitActionKind::Stage,
                paths: vec!["README.md".to_string()],
                message: None,
                branch: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(stage_res.ok);

    let commit_res: RemoteGitActionResult = serde_json::from_value(
        client
            .request(RemoteCommand::WorkspaceGitAction {
                workspace_id: ws_id.clone(),
                action: RemoteGitActionKind::Commit,
                paths: Vec::new(),
                message: Some("feat: add second line".to_string()),
                branch: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(commit_res.ok);

    // 3. Create branch and verify branches list + remote checkout + option injection guard.
    run_std_git(&["branch", "feature-x"]);

    let branches: RemoteGitBranchesPayload = serde_json::from_value(
        client
            .request(RemoteCommand::WorkspaceGitBranches {
                workspace_id: ws_id.clone(),
            })
            .await
            .unwrap(),
    )
    .unwrap();

    assert!(
        branches
            .branches
            .iter()
            .any(|b| b.name == "main" && b.current)
    );
    assert!(
        branches
            .branches
            .iter()
            .any(|b| b.name == "feature-x" && !b.current)
    );

    let checkout_res: RemoteGitActionResult = serde_json::from_value(
        client
            .request(RemoteCommand::WorkspaceGitAction {
                workspace_id: ws_id.clone(),
                action: RemoteGitActionKind::Checkout,
                paths: Vec::new(),
                message: None,
                branch: Some("feature-x".to_string()),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(checkout_res.ok);

    let bad_branch_err = client
        .request(RemoteCommand::WorkspaceGitAction {
            workspace_id: ws_id,
            action: RemoteGitActionKind::Checkout,
            paths: Vec::new(),
            message: None,
            branch: Some("--force".to_string()),
        })
        .await
        .unwrap_err();

    assert!(
        matches!(bad_branch_err, RemoteTransportError::Rpc(ref rpc) if rpc.code == RemoteErrorCode::BadRequest),
        "expected BadRequest on option-like branch name, got {bad_branch_err:?}"
    );

    drop(client);
    env.host.shutdown();
}

#[tokio::test]
async fn workbench_side_chat_fts_search_workspace_crud_and_trust() {
    use std::fs;

    use nmd_remote_core::protocol::{
        RemoteChatSummary, RemoteGlobalSearchPayload, RemoteRepoScriptTrustSummary,
        RemoteWorkspaceSummary,
    };

    let env = TestRemoteHost::start().await;
    let main_chat = env
        .seed_workspace_and_chat("ws-wb", "Workbench Repo", "Alpha Phoenix Planning")
        .await;
    let ws_id = main_chat.workspace_id.clone();
    let port = free_loopback_port();

    env.host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("Workbench Host".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(port),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    let pairing = env.host.start_pairing().await.unwrap();
    let (client_key, identity, client_store, paired_record) = env
        .pair_client([0x41u8; 32], "Workbench Client", &pairing.pairing_uri)
        .await;

    let (client, mut events_rx) = TestRemoteHost::spawn_client(
        &paired_record,
        client_key,
        identity,
        client_store,
        NetworkPreference::LanOnly,
    );

    wait_client_state(
        &mut events_rx,
        |st| {
            matches!(st, HostConnectionState::Online { path } if *path == RemoteConnectionPath::Lan)
        },
        "workbench client online",
    )
    .await;

    // 1. Side Chat lifecycle: create -> list -> promote -> create second -> delete.
    let side1: RemoteChatSummary = serde_json::from_value(
        client
            .request(RemoteCommand::SideChatCreate {
                parent_chat_id: main_chat.chat_id.clone(),
                title: Some("Side Branch A".to_string()),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(side1.parent_chat_id.as_ref(), Some(&main_chat.chat_id));

    let side_list: Vec<RemoteChatSummary> = serde_json::from_value(
        client
            .request(RemoteCommand::SideChatList {
                parent_chat_id: main_chat.chat_id.clone(),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(side_list.len(), 1);
    assert_eq!(side_list[0].chat_id, side1.chat_id);

    let promoted: RemoteChatSummary = serde_json::from_value(
        client
            .request(RemoteCommand::SideChatPromote {
                chat_id: side1.chat_id.clone(),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(promoted.chat_id, side1.chat_id);

    let side2: RemoteChatSummary = serde_json::from_value(
        client
            .request(RemoteCommand::SideChatCreate {
                parent_chat_id: main_chat.chat_id.clone(),
                title: Some("Side Branch B".to_string()),
            })
            .await
            .unwrap(),
    )
    .unwrap();

    client
        .request(RemoteCommand::SideChatDelete {
            chat_id: side2.chat_id,
        })
        .await
        .unwrap();

    let side_after: Vec<RemoteChatSummary> = serde_json::from_value(
        client
            .request(RemoteCommand::SideChatList {
                parent_chat_id: main_chat.chat_id.clone(),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(side_after.is_empty());

    // 2. Global FTS Search finds chat by title.
    let search: RemoteGlobalSearchPayload = serde_json::from_value(
        client
            .request(RemoteCommand::ChatsSearch {
                query: "Phoenix".to_string(),
                workspace_id: None,
                limit: Some(10),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(search.hits.iter().any(|h| h.chat_id == main_chat.chat_id));

    // 3. Workspace add -> update -> remove(keep_data=true) -> list_removed -> restore.
    let extra_dir = env.dir.path().join("extra-repo");
    fs::create_dir_all(&extra_dir).unwrap();

    let added: RemoteWorkspaceSummary = serde_json::from_value(
        client
            .request(RemoteCommand::WorkspaceAdd {
                name: "Extra Repo".to_string(),
                root_path: extra_dir.to_string_lossy().into_owned(),
                default_provider_id: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(added.name, "Extra Repo");

    let updated_ws: RemoteWorkspaceSummary = serde_json::from_value(
        client
            .request(RemoteCommand::WorkspaceUpdate {
                workspace_id: added.id.clone(),
                name: Some("Renamed Repo".to_string()),
                default_provider_id: None,
                pinned: Some(true),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(updated_ws.name, "Renamed Repo");

    client
        .request(RemoteCommand::WorkspaceRemove {
            workspace_id: added.id.clone(),
            keep_data: Some(true),
        })
        .await
        .unwrap();

    let removed_list: Vec<RemoteWorkspaceSummary> = serde_json::from_value(
        client
            .request(RemoteCommand::WorkspaceListRemoved)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(removed_list.iter().any(|w| w.id == added.id));

    let restored: RemoteWorkspaceSummary = serde_json::from_value(
        client
            .request(RemoteCommand::WorkspaceRestore {
                workspace_id: added.id.clone(),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(restored.id, added.id);

    // 4. Repo Script Trust approve & list.
    let trust: RemoteRepoScriptTrustSummary = serde_json::from_value(
        client
            .request(RemoteCommand::WorkspaceTrustApprove {
                workspace_id: ws_id.clone(),
                target_key: "script:ci".to_string(),
                latest_hash: Some("deadbeef".to_string()),
                always_trust: Some(true),
                approved_files: vec!["scripts/ci.sh".to_string()],
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(trust.always_trust);

    let trusts: Vec<RemoteRepoScriptTrustSummary> = serde_json::from_value(
        client
            .request(RemoteCommand::WorkspaceTrustList {
                workspace_id: ws_id,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(trusts.len(), 1);
    assert_eq!(trusts[0].target_key, "script:ci");

    drop(client);
    env.host.shutdown();
}

#[tokio::test]
async fn workbench_bots_mcp_diagnostics_and_admin_scope_enforcement() {
    use nmd_bot::{BotRuntimeService, BotServiceConfig};
    use nmd_protocol::bot::{BotAutomationSchedule, BotAutomationTargetMode};
    use nmd_remote_core::protocol::{
        RemoteBotAutomationSummary, RemoteBotFileKind, RemoteBotFilePayload,
        RemoteBotFilesMetaPayload, RemoteBotSummary, RemoteMcpServerScope, RemoteMcpServerSummary,
        RemoteMcpTransportKind, RemotePairedPeerSummary, RemoteWorkbenchDiagnosticsPayload,
    };

    let env = TestRemoteHost::start().await;
    let chat = env
        .seed_workspace_and_chat("ws-admin", "Admin Repo", "Admin Chat")
        .await;
    let provider_id = chat.provider_id.clone().unwrap();
    let port = free_loopback_port();

    env.host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("Admin Host".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(port),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    let bot_service = BotRuntimeService::start(BotServiceConfig {
        db: env.db.clone(),
        chat_runtime: Arc::clone(&env.runtime),
        bots_root: env.dir.path().join("bots"),
    })
    .await
    .unwrap();
    env.host.set_bot_service(Some(bot_service.clone()));

    let pairing = env.host.start_pairing().await.unwrap();
    let (client_key, identity, client_store, paired_record) = env
        .pair_client([0x42u8; 32], "Admin Client", &pairing.pairing_uri)
        .await;
    let client_device_id = client_key.device_id();

    let (client, mut events_rx) = TestRemoteHost::spawn_client(
        &paired_record,
        client_key,
        identity,
        client_store,
        NetworkPreference::LanOnly,
    );

    wait_client_state(
        &mut events_rx,
        |st| {
            matches!(st, HostConnectionState::Online { path } if *path == RemoteConnectionPath::Lan)
        },
        "admin client online",
    )
    .await;

    // 1. Bot CRUD + SOUL.md/MEMORY.md + Automation Upsert/Delete.
    let created_bot: RemoteBotSummary = serde_json::from_value(
        client
            .request(RemoteCommand::BotCreate {
                name: "Release Bot".to_string(),
                provider_id: provider_id.clone(),
                description: Some("Watches releases".to_string()),
                model_override: Some("claude-sonnet-4-5".to_string()),
                thought_level_override: Some("high".to_string()),
                permission_mode: None,
                avatar_emoji: None,
                avatar_color: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(created_bot.name, "Release Bot");

    client
        .request(RemoteCommand::BotWriteFile {
            bot_id: created_bot.bot_id.clone(),
            file: RemoteBotFileKind::Soul,
            content: "# Soul\nShip cleanly.\n".to_string(),
        })
        .await
        .unwrap();

    client
        .request(RemoteCommand::BotWriteFile {
            bot_id: created_bot.bot_id.clone(),
            file: RemoteBotFileKind::Memory,
            content: "- Prefer fast rollback\n".to_string(),
        })
        .await
        .unwrap();

    let files_meta: RemoteBotFilesMetaPayload = serde_json::from_value(
        client
            .request(RemoteCommand::BotGetFilesMeta {
                bot_id: created_bot.bot_id.clone(),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(files_meta.soul_bytes > 0);
    assert!(files_meta.memory_bytes > 0);
    assert!(files_meta.agents_bytes > 0);

    let soul_file: RemoteBotFilePayload = serde_json::from_value(
        client
            .request(RemoteCommand::BotReadFile {
                bot_id: created_bot.bot_id.clone(),
                file: RemoteBotFileKind::Soul,
                offset_bytes: None,
                max_bytes: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(soul_file.content.contains("Ship cleanly."));

    let memory_file: RemoteBotFilePayload = serde_json::from_value(
        client
            .request(RemoteCommand::BotReadFile {
                bot_id: created_bot.bot_id.clone(),
                file: RemoteBotFileKind::Memory,
                offset_bytes: None,
                max_bytes: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(memory_file.content.contains("Prefer fast rollback"));

    let auto: RemoteBotAutomationSummary = serde_json::from_value(
        client
            .request(RemoteCommand::BotAutomationUpsert {
                automation_id: None,
                bot_id: created_bot.bot_id.clone(),
                name: "Hourly Check".to_string(),
                prompt: "Check CI".to_string(),
                schedule: BotAutomationSchedule::Hourly { minute: 0 },
                timezone: Some("UTC".to_string()),
                target_mode: Some(BotAutomationTargetMode::HomeChat),
                precheck: None,
                pipeline: None,
                clear_precheck: false,
                clear_pipeline: false,
                enabled: Some(true),
                missed_run_grace_ms: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(auto.name, "Hourly Check");

    client
        .request(RemoteCommand::BotAutomationDelete {
            automation_id: auto.automation_id,
        })
        .await
        .unwrap();

    let renamed_bot: RemoteBotSummary = serde_json::from_value(
        client
            .request(RemoteCommand::BotUpdate {
                bot_id: created_bot.bot_id.clone(),
                name: Some("Ops Bot".to_string()),
                paused: Some(true),
                provider_id: None,
                model_override: None,
                thought_level_override: None,
                permission_mode: None,
                avatar_emoji: None,
                avatar_color: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(renamed_bot.name, "Ops Bot");
    assert!(renamed_bot.paused);

    // 2. MCP CRUD (redacted) + Diagnostics + Paired Peers list.
    let mcp: RemoteMcpServerSummary = serde_json::from_value(
        client
            .request(RemoteCommand::McpServerUpsert {
                id: None,
                name: "local-docs".to_string(),
                scope: RemoteMcpServerScope::Global,
                workspace_id: None,
                transport: RemoteMcpTransportKind::Stdio,
                command: Some("echo".to_string()),
                args: vec!["hello".to_string()],
                url: None,
                enabled: Some(true),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(mcp.name, "local-docs");

    let mcp_list: Vec<RemoteMcpServerSummary> = serde_json::from_value(
        client
            .request(RemoteCommand::McpServerList { workspace_id: None })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(mcp_list.len(), 1);
    assert_eq!(mcp_list[0].id, mcp.id);

    let diag: RemoteWorkbenchDiagnosticsPayload = serde_json::from_value(
        client
            .request(RemoteCommand::WorkbenchDiagnostics)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(diag.host_name, "Admin Host");
    assert_eq!(diag.mcp_server_count, 1);
    assert_eq!(diag.bot_count, 1);
    assert_eq!(diag.connected_device_count, 1);

    let peers: Vec<RemotePairedPeerSummary> = serde_json::from_value(
        client
            .request(RemoteCommand::RemotePeersList)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(peers.len(), 1);
    assert!(peers[0].connected);

    // 3. Switch device to read-only: admin/bot/chat mutations return Forbidden while read-only
    //    diagnostics and MCP/peer listing continue succeeding.
    env.host
        .set_device_scopes(&client_device_id, RemoteCapabilityScopes::read_only())
        .await
        .unwrap();

    for blocked in [
        RemoteCommand::McpServerDelete {
            server_id: mcp.id.clone(),
        },
        RemoteCommand::BotDelete {
            bot_id: created_bot.bot_id.clone(),
            remove_home_dir: Some(false),
        },
        RemoteCommand::SideChatCreate {
            parent_chat_id: chat.chat_id.clone(),
            title: None,
        },
        RemoteCommand::RemotePeerRevoke {
            device_id: client_device_id.clone(),
        },
    ] {
        let err = client.request(blocked).await.unwrap_err();
        assert!(
            matches!(err, RemoteTransportError::Rpc(ref rpc) if rpc.code == RemoteErrorCode::Forbidden),
            "expected Forbidden in read-only mode, got {err:?}"
        );
    }

    let diag_ro: RemoteWorkbenchDiagnosticsPayload = serde_json::from_value(
        client
            .request(RemoteCommand::WorkbenchDiagnostics)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(diag_ro.mcp_server_count, 1);

    // Restore scopes and clean up bot & MCP server.
    env.host
        .set_device_scopes(
            &client_device_id,
            RemoteCapabilityScopes::personal_default(),
        )
        .await
        .unwrap();

    client
        .request(RemoteCommand::McpServerDelete { server_id: mcp.id })
        .await
        .unwrap();

    client
        .request(RemoteCommand::BotDelete {
            bot_id: created_bot.bot_id,
            remove_home_dir: Some(true),
        })
        .await
        .unwrap();

    drop(client);
    env.host.shutdown();
    bot_service.shutdown().await;
}

#[tokio::test]
async fn duplex_single_channel_asymmetric_nat_bidirectional_rpc_and_scopes() {
    use nmd_remote::pair_mutual_with_uri;
    use nmd_remote_core::encode_public_key_b64;
    use nmd_remote_core::protocol::{RemoteFsReadTextPayload, RemotePairingMode};
    use nmd_storage::records::StoredRemotePairedDevice;

    // Host A accepts inbound LAN connections; Host B simulates a machine behind symmetric NAT
    // (LAN disabled, unreachable directly).
    let env_a = TestRemoteHost::start().await;
    let env_b = TestRemoteHost::start().await;

    let _chat_a = env_a
        .seed_workspace_and_chat("ws-a", "Host A Repo", "Chat A")
        .await;
    let chat_b = env_b
        .seed_workspace_and_chat("ws-b", "Host B Repo", "Chat B")
        .await;

    let port_a = free_loopback_port();

    env_a
        .host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("Host A".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(port_a),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    // Host B keeps LAN disabled so Host A cannot dial B directly.
    env_b
        .host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("Host B NAT".to_string()),
            lan_enabled: Some(false),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    let pairing_a = env_a
        .host
        .start_pairing_with_mode(RemotePairingMode::Mutual)
        .await
        .unwrap();

    let b_key = env_b.host.device_key();
    let b_id = env_b.host.host_id();
    let a_id = env_a.host.host_id();

    let b_identity = ClientIdentityMeta {
        device_name: "Host B NAT".to_string(),
        platform: RemoteDevicePlatform::Macos,
        app_version: "3.0.0".to_string(),
    };

    let b_offer = env_b.host.build_host_offer().await;
    let pair_uri = pairing_a.pairing_uri.clone();

    let outcome = pair_mutual_with_uri(&b_key, &b_identity, Some(b_offer), &pair_uri)
        .await
        .unwrap();
    assert!(outcome.mutual_accepted);

    // Persist A as an authorized inbound peer on Host B (same as DesktopRemoteClientManager).
    let a_pub_b64 = encode_public_key_b64(&outcome.host_public_key);

    let a_record = StoredRemotePairedDevice {
        device_id: a_id.clone(),
        public_key_b64: a_pub_b64,
        name: "Host A".to_string(),
        platform: RemoteDevicePlatform::Macos,
        app_version: "3.0.0".to_string(),
        paired_at_ms: 100,
        last_seen_at_ms: 100,
        last_hello_ms: 0,
        push_endpoint: None,
        push_token: None,
        push_environment: None,
        push_key_enc: None,
        push_types: Vec::new(),
        scopes: RemoteCapabilityScopes::personal_default(),
    };

    env_b
        .db
        .write(move |db| db.upsert_remote_paired_device(&a_record))
        .await
        .unwrap();

    // ONLY Host B dials Host A, binding its local RemoteHostService for duplex.v1!
    let store_b = Arc::new(
        PairedHostStore::open_sqlite(
            env_b.db.clone(),
            Arc::clone(env_b.runtime.cipher()),
            env_b.host.device_key(),
        )
        .await
        .unwrap(),
    );

    store_b
        .upsert_async(outcome.outbound_host.clone())
        .await
        .unwrap();

    let (events_tx, mut events_rx) = broadcast::channel(64);

    let client_b = RemoteHostClient::spawn(
        a_id.clone(),
        env_b.host.device_key(),
        ClientIdentityMeta {
            device_name: "Host B NAT".to_string(),
            platform: RemoteDevicePlatform::Macos,
            app_version: "3.0.0".to_string(),
        },
        store_b,
        NetworkPreference::LanOnly,
        events_tx,
    );
    client_b.set_duplex_host(Some(env_b.host.clone()));

    wait_client_state(
        &mut events_rx,
        |st| {
            matches!(st, HostConnectionState::Online { path } if *path == RemoteConnectionPath::Lan)
        },
        "client_b online over duplex channel",
    )
    .await;

    assert!(env_a.host.has_duplex_channel(&b_id));

    // 1. Forward RPC (B -> A) and Reverse RPC (A -> B) work simultaneously over the single channel!
    let (fwd_info, rev_info) = tokio::join!(
        client_b.request(RemoteCommand::HostInfo),
        env_a
            .host
            .request_duplex_peer(&b_id, RemoteCommand::HostInfo),
    );
    let fwd: RemoteHostInfo = serde_json::from_value(fwd_info.unwrap()).unwrap();
    let rev: RemoteHostInfo = serde_json::from_value(rev_info.unwrap()).unwrap();
    assert_eq!(fwd.host_name, "Host A");
    assert_eq!(rev.host_name, "Host B NAT");

    // 2. Host A writes and reads a file inside Host B's workspace over B's single outbound socket!
    env_a
        .host
        .request_duplex_peer(
            &b_id,
            RemoteCommand::FsWriteText {
                workspace_id: chat_b.workspace_id.clone(),
                relative_path: "duplex_note.txt".to_string(),
                content: "written from Host A across NAT\n".to_string(),
                expected_sha256: None,
            },
        )
        .await
        .unwrap();

    let read_back: RemoteFsReadTextPayload = serde_json::from_value(
        env_a
            .host
            .request_duplex_peer(
                &b_id,
                RemoteCommand::FsReadText {
                    workspace_id: chat_b.workspace_id.clone(),
                    relative_path: "duplex_note.txt".to_string(),
                    max_bytes: None,
                    offset_bytes: None,
                },
            )
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(read_back.text, "written from Host A across NAT\n");

    // 3. Host B downgrades Host A to read-only: reverse duplex write immediately returns Forbidden!
    env_b
        .host
        .set_device_scopes(&a_id, RemoteCapabilityScopes::read_only())
        .await
        .unwrap();

    let ro_err = env_a
        .host
        .request_duplex_peer(
            &b_id,
            RemoteCommand::FsWriteText {
                workspace_id: chat_b.workspace_id,
                relative_path: "blocked.txt".to_string(),
                content: "nope".to_string(),
                expected_sha256: None,
            },
        )
        .await
        .unwrap_err();

    assert!(
        matches!(ro_err, RemoteTransportError::Rpc(ref rpc) if rpc.code == RemoteErrorCode::Forbidden),
        "expected Forbidden on reverse duplex write in read-only mode, got {ro_err:?}"
    );

    // Read-only ping from A -> B still works.
    let rev_ping = env_a
        .host
        .request_duplex_peer(&b_id, RemoteCommand::Ping)
        .await
        .unwrap();
    assert_eq!(rev_ping["ok"], true);

    drop(client_b);
    env_b.host.shutdown();
    env_a.host.shutdown();
}

#[tokio::test]
async fn remote_delegation_mcp_provider_executes_all_twelve_tools_and_respects_bot_modes() {
    use std::fs;
    use std::process::Command as StdCommand;

    use nmd_base::id::{ChatId, DeviceId};
    use nmd_bot::{
        AutomationSchedulerConfig, AutomationSchedulerService, BotRuntimeService, BotServiceConfig,
        CreateBotAutomationRequest, CreateBotInput,
    };
    use nmd_chat::agent_client::BoxFuture;
    use nmd_chat::mcp::{BotMcpContext, BuiltinMcpGrant, BuiltinToolProvider};
    use nmd_protocol::bot::{BotAutomationSchedule, BotAutomationTargetMode, BotSessionMode};
    use nmd_remote::{
        REMOTE_BOT_GET_DETAIL_TOOL_NAME, REMOTE_BOT_LIST_TOOL_NAME,
        REMOTE_BOT_TRIGGER_AUTOMATION_TOOL_NAME, REMOTE_CHAT_CREATE_TOOL_NAME,
        REMOTE_CHAT_READ_DIFF_TOOL_NAME, REMOTE_CHAT_READ_ITEM_TOOL_NAME,
        REMOTE_CHAT_READ_TOOL_NAME, REMOTE_CHAT_SEND_TOOL_NAME, REMOTE_FS_LIST_TOOL_NAME,
        REMOTE_FS_READ_TOOL_NAME, REMOTE_FS_WRITE_TOOL_NAME, REMOTE_GIT_DIFF_TOOL_NAME,
        REMOTE_GIT_STATUS_TOOL_NAME, REMOTE_LIST_PEERS_TOOL_NAME, REMOTE_SEARCH_CHATS_TOOL_NAME,
        RemoteDelegationBackend, RemoteDelegationMcpProvider, RemoteDelegationPeerInfo,
        RemoteDelegationProviderRef, RemoteDelegationWorkspaceRef,
    };
    use serde_json::{Map, Value, json};

    struct TestDelegationBackend {
        peers: Vec<RemoteDelegationPeerInfo>,
        client: Option<RemoteHostClient>,
    }

    impl RemoteDelegationBackend for TestDelegationBackend {
        fn list_peers(&self) -> Vec<RemoteDelegationPeerInfo> {
            self.peers.clone()
        }

        fn request(
            &self,
            _host_id: DeviceId,
            command: RemoteCommand,
        ) -> BoxFuture<'_, Result<Value, RemoteTransportError>> {
            let client = self.client.clone();

            Box::pin(async move {
                let Some(client) = client else {
                    return Err(RemoteTransportError::Config("no peer connected".into()));
                };
                client.request(command).await
            })
        }
    }

    let grant_normal = BuiltinMcpGrant {
        chat_id: ChatId::from("local-chat"),
        workspace_roots: Vec::new(),
        allow_file_read: true,
        bot_context: None,
    };

    // 0. When no remote peers are paired, zero tools are advertised.
    let empty_provider = RemoteDelegationMcpProvider::new(Arc::new(TestDelegationBackend {
        peers: Vec::new(),
        client: None,
    }));
    assert!(empty_provider.list_tools(&grant_normal).is_empty());

    // Start remote Host B with a git repo, chat, Bot, and Automation.
    let env = TestRemoteHost::start().await;
    let repo_dir = env.dir.path().join("mcp-repo");
    fs::create_dir_all(&repo_dir).unwrap();

    let run_git = |args: &[&str]| {
        let st = StdCommand::new("git")
            .current_dir(&repo_dir)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };

    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.email", "mcp@niumadev.local"]);
    run_git(&["config", "user.name", "MCP Test"]);
    fs::write(repo_dir.join("README.md"), "base line\n").unwrap();
    run_git(&["add", "README.md"]);
    run_git(&["commit", "-m", "init"]);

    let seeded_chat = env
        .seed_workspace_at_path_and_chat("ws-mcp", "MCP Repo", &repo_dir, "Migration Design")
        .await;
    let provider_id = seeded_chat.provider_id.clone().unwrap();
    let ws_id = seeded_chat.workspace_id.clone();

    let bot_service = BotRuntimeService::start(BotServiceConfig {
        db: env.db.clone(),
        chat_runtime: Arc::clone(&env.runtime),
        bots_root: env.dir.path().join("bots"),
    })
    .await
    .unwrap();

    let scheduler = AutomationSchedulerService::start(AutomationSchedulerConfig::new(
        env.db.clone(),
        Arc::clone(&env.runtime),
        bot_service.clone(),
    ))
    .await
    .unwrap();

    env.host
        .set_bot_services(Some(bot_service.clone()), Some(scheduler.clone()));

    let created_bot = bot_service
        .create_bot(CreateBotInput {
            name: "Remote Ops".to_string(),
            description: None,
            provider_id: provider_id.clone(),
            model_override: None,
            thought_level_override: None,
            permission_mode: None,
            avatar_emoji: None,
            avatar_color: None,
        })
        .await
        .unwrap();

    let automation = bot_service
        .create_automation(CreateBotAutomationRequest {
            bot_id: created_bot.bot.id.clone(),
            name: "Health Sweep".to_string(),
            prompt: "Run health check".to_string(),
            schedule: BotAutomationSchedule::Hourly { minute: 15 },
            timezone: Some("UTC".to_string()),
            target_mode: BotAutomationTargetMode::HomeChat,
            precheck: None,
            pipeline: None,
            enabled: true,
            missed_run_grace_ms: None,
        })
        .await
        .unwrap();

    let port = free_loopback_port();

    env.host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("Worker Mac".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(port),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    let pairing = env.host.start_pairing().await.unwrap();
    let (client_key, identity, client_store, paired_record) = env
        .pair_client([0x43u8; 32], "Coordinator Mac", &pairing.pairing_uri)
        .await;
    let host_id = paired_record.host_id.clone();

    let (client, mut events_rx) = TestRemoteHost::spawn_client(
        &paired_record,
        client_key,
        identity,
        client_store,
        NetworkPreference::LanOnly,
    );

    wait_client_state(
        &mut events_rx,
        |st| {
            matches!(st, HostConnectionState::Online { path } if *path == RemoteConnectionPath::Lan)
        },
        "mcp client online",
    )
    .await;

    let provider = RemoteDelegationMcpProvider::new(Arc::new(TestDelegationBackend {
        peers: vec![RemoteDelegationPeerInfo {
            host_id: host_id.clone(),
            host_name: "Worker Mac".to_string(),
            platform: RemoteDevicePlatform::Macos,
            online: true,
            connection_path: "lan".to_string(),
            workspaces: vec![RemoteDelegationWorkspaceRef {
                id: ws_id.clone(),
                name: "MCP Repo".to_string(),
                git_branch: Some("main".to_string()),
            }],
            providers: vec![RemoteDelegationProviderRef {
                id: provider_id.clone(),
                name: "Mock".to_string(),
                enabled: true,
            }],
        }],
        client: Some(client.clone()),
    }));

    // Verify full 15 tools for standard chats, 11 read-only tools for read-only Bot mode.
    assert_eq!(provider.list_tools(&grant_normal).len(), 15);

    let grant_readonly_bot = BuiltinMcpGrant {
        chat_id: ChatId::from("bot-chat"),
        workspace_roots: Vec::new(),
        allow_file_read: true,
        bot_context: Some(BotMcpContext {
            bot_id: created_bot.bot.id.clone(),
            mode: BotSessionMode::ReadOnly,
            is_worker_session: false,
        }),
    };
    assert_eq!(provider.list_tools(&grant_readonly_bot).len(), 11);

    let call = |name: &'static str, body: Value, grant: BuiltinMcpGrant| {
        let map: Map<String, Value> = body.as_object().cloned().unwrap_or_default();
        let prov = &provider;

        async move {
            prov.call_tool(name, map, &grant)
                .await
                .expect("tool handled")
        }
    };

    // Read-only Bot mode rejects write tools cleanly.
    let ro_write = call(
        REMOTE_FS_WRITE_TOOL_NAME,
        json!({
            "host_id": host_id.as_str(),
            "workspace_id": ws_id.as_str(),
            "relative_path": "blocked.txt",
            "content": "nope"
        }),
        grant_readonly_bot,
    )
    .await;
    assert_eq!(ro_write.is_error, Some(true));

    // Exercise all 12 tools end-to-end!
    let r1 = call(REMOTE_LIST_PEERS_TOOL_NAME, json!({}), grant_normal.clone()).await;
    assert_ne!(r1.is_error, Some(true));
    assert_eq!(
        r1.structured_content.as_ref().unwrap()["peers"][0]["hostName"],
        "Worker Mac"
    );

    let r2 = call(
        REMOTE_SEARCH_CHATS_TOOL_NAME,
        json!({ "host_id": host_id.as_str(), "query": "Migration" }),
        grant_normal.clone(),
    )
    .await;
    assert_ne!(r2.is_error, Some(true));
    assert!(
        !r2.structured_content.as_ref().unwrap()["hits"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let r3 = call(
        REMOTE_FS_WRITE_TOOL_NAME,
        json!({
            "host_id": host_id.as_str(),
            "workspace_id": ws_id.as_str(),
            "relative_path": "README.md",
            "content": "base line\nadded by remote MCP\n"
        }),
        grant_normal.clone(),
    )
    .await;
    assert_ne!(r3.is_error, Some(true));

    let r4 = call(
        REMOTE_FS_LIST_TOOL_NAME,
        json!({ "host_id": host_id.as_str(), "workspace_id": ws_id.as_str() }),
        grant_normal.clone(),
    )
    .await;
    assert_ne!(r4.is_error, Some(true));

    let r5 = call(
        REMOTE_FS_READ_TOOL_NAME,
        json!({
            "host_id": host_id.as_str(),
            "workspace_id": ws_id.as_str(),
            "relative_path": "README.md"
        }),
        grant_normal.clone(),
    )
    .await;

    assert_eq!(
        r5.structured_content.as_ref().unwrap()["text"],
        "base line\nadded by remote MCP\n"
    );

    let r6 = call(
        REMOTE_GIT_STATUS_TOOL_NAME,
        json!({ "host_id": host_id.as_str(), "workspace_id": ws_id.as_str() }),
        grant_normal.clone(),
    )
    .await;
    assert_eq!(r6.structured_content.as_ref().unwrap()["branch"], "main");

    let r7 = call(
        REMOTE_GIT_DIFF_TOOL_NAME,
        json!({
            "host_id": host_id.as_str(),
            "workspace_id": ws_id.as_str(),
            "path": "README.md"
        }),
        grant_normal.clone(),
    )
    .await;

    assert!(
        r7.structured_content.as_ref().unwrap()["diff"]
            .as_str()
            .unwrap()
            .contains("+added by remote MCP")
    );

    let r8 = call(
        REMOTE_CHAT_CREATE_TOOL_NAME,
        json!({
            "host_id": host_id.as_str(),
            "workspace_id": ws_id.as_str(),
            "provider_id": provider_id.as_str(),
            "title": "Delegated Task"
        }),
        grant_normal.clone(),
    )
    .await;

    let new_chat_id = r8.structured_content.as_ref().unwrap()["chatId"]
        .as_str()
        .unwrap()
        .to_string();

    let r9 = call(
        REMOTE_CHAT_SEND_TOOL_NAME,
        json!({
            "host_id": host_id.as_str(),
            "chat_id": new_chat_id,
            "text": "Summarize README.md"
        }),
        grant_normal.clone(),
    )
    .await;
    assert_ne!(r9.is_error, Some(true));

    let r10 = call(
        REMOTE_CHAT_READ_TOOL_NAME,
        json!({
            "host_id": host_id.as_str(),
            "chat_id": new_chat_id,
            "max_messages": 10
        }),
        grant_normal.clone(),
    )
    .await;
    assert_ne!(r10.is_error, Some(true));
    assert_eq!(
        r10.structured_content.as_ref().unwrap()["chatId"],
        new_chat_id
    );

    let r11 = call(
        REMOTE_BOT_LIST_TOOL_NAME,
        json!({ "host_id": host_id.as_str() }),
        grant_normal.clone(),
    )
    .await;

    assert_eq!(
        r11.structured_content.as_ref().unwrap()[0]["name"],
        "Remote Ops"
    );

    let r12 = call(
        REMOTE_BOT_TRIGGER_AUTOMATION_TOOL_NAME,
        json!({
            "host_id": host_id.as_str(),
            "automation_id": automation.id.as_str()
        }),
        grant_normal.clone(),
    )
    .await;
    assert_ne!(r12.is_error, Some(true));
    let run_id = r12.structured_content.as_ref().unwrap()["runId"]
        .as_str()
        .expect("runId")
        .to_string();

    // Exercise L2 MCP tools: remote_bot_get_detail (bot overview, automation detail, run detail),
    // remote_chat_read_item, and remote_chat_read_diff validation.
    let r13 = call(
        REMOTE_BOT_GET_DETAIL_TOOL_NAME,
        json!({
            "host_id": host_id.as_str(),
            "bot_id": created_bot.bot.id.as_str()
        }),
        grant_normal.clone(),
    )
    .await;
    assert_ne!(r13.is_error, Some(true));
    assert_eq!(
        r13.structured_content.as_ref().unwrap()["bot"]["name"],
        "Remote Ops"
    );

    let r13_auto = call(
        REMOTE_BOT_GET_DETAIL_TOOL_NAME,
        json!({
            "host_id": host_id.as_str(),
            "automation_id": automation.id.as_str()
        }),
        grant_normal.clone(),
    )
    .await;
    assert_ne!(r13_auto.is_error, Some(true));
    assert_eq!(
        r13_auto.structured_content.as_ref().unwrap()["automationId"],
        automation.id.as_str()
    );

    let r13_run = call(
        REMOTE_BOT_GET_DETAIL_TOOL_NAME,
        json!({
            "host_id": host_id.as_str(),
            "run_id": run_id
        }),
        grant_normal.clone(),
    )
    .await;
    assert_ne!(r13_run.is_error, Some(true));
    assert_eq!(
        r13_run.structured_content.as_ref().unwrap()["runId"],
        run_id
    );

    // remote_chat_read includes itemId on projected messages so remote_chat_read_item can fetch full content.
    let read_msgs = r10.structured_content.as_ref().unwrap()["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    if let Some(first_item_id) = read_msgs
        .first()
        .and_then(|m| m.get("itemId"))
        .and_then(|v| v.as_str())
    {
        let r14 = call(
            REMOTE_CHAT_READ_ITEM_TOOL_NAME,
            json!({
                "host_id": host_id.as_str(),
                "chat_id": new_chat_id,
                "item_ids": [first_item_id],
                "fields": ["text"]
            }),
            grant_normal.clone(),
        )
        .await;
        assert_ne!(r14.is_error, Some(true));
        assert!(r14.structured_content.as_ref().unwrap()["items"].is_array());
    }

    // remote_chat_read_diff cleanly reports missing item/diff when absent.
    let r15 = call(
        REMOTE_CHAT_READ_DIFF_TOOL_NAME,
        json!({
            "host_id": host_id.as_str(),
            "chat_id": new_chat_id,
            "item_id": "non-existent-item",
            "path": "README.md"
        }),
        grant_normal,
    )
    .await;
    assert_eq!(r15.is_error, Some(true));

    // Verify L1/L2 composer metadata, directory pagination, git numstat, and memory history RPCs:
    use nmd_protocol::bot::BotMemoryHistoryEntry;
    use nmd_remote_core::protocol::{
        RemoteBotFileKind, RemoteBotFilePayload, RemoteBotMemoryHistoryPage, RemoteBotRunsPage,
        RemoteComposerMetaPayload, RemoteFsListPayload, RemoteGitStatusPayload,
    };

    let composer_meta: RemoteComposerMetaPayload = serde_json::from_value(
        client
            .request(RemoteCommand::ChatGetComposerMeta {
                chat_id: ChatId::from(new_chat_id.as_str()),
            })
            .await
            .expect("ChatGetComposerMeta"),
    )
    .unwrap();
    assert_eq!(composer_meta.chat_id, ChatId::from(new_chat_id.as_str()));

    let paged_fs: RemoteFsListPayload = serde_json::from_value(
        client
            .request(RemoteCommand::FsListDir {
                workspace_id: ws_id.clone(),
                relative_path: None,
                show_hidden: Some(false),
                offset: Some(0),
                limit: Some(1),
            })
            .await
            .expect("paged FsListDir"),
    )
    .unwrap();
    assert_eq!(paged_fs.entries.len(), 1);
    assert!(paged_fs.total_entries >= 1);

    let git_numstat: RemoteGitStatusPayload = serde_json::from_value(
        client
            .request(RemoteCommand::WorkspaceGitStatus {
                workspace_id: ws_id.clone(),
                limit: Some(50),
                include_numstat: Some(true),
            })
            .await
            .expect("WorkspaceGitStatus with numstat"),
    )
    .unwrap();

    let readme_status = git_numstat
        .files
        .iter()
        .find(|f| f.path == "README.md")
        .expect("README.md in git status");
    assert!(readme_status.added.is_some());

    let large_memory = format!(
        "Line 1: keep deploys fast\nLine 2: prefer small diffs\n{}",
        "memory-audit-entry-line\n".repeat(80)
    );

    let mem_write = client
        .request(RemoteCommand::BotWriteFile {
            bot_id: created_bot.bot.id.clone(),
            file: RemoteBotFileKind::Memory,
            content: large_memory.clone(),
        })
        .await
        .expect("BotWriteFile memory");
    assert!(mem_write.get("historyEntry").is_some());

    let mem_page: RemoteBotMemoryHistoryPage = serde_json::from_value(
        client
            .request(RemoteCommand::BotListMemoryHistory {
                bot_id: created_bot.bot.id.clone(),
                before_id: None,
                limit: Some(10),
            })
            .await
            .expect("BotListMemoryHistory L1"),
    )
    .unwrap();
    assert!(!mem_page.entries.is_empty());

    let first_hist = &mem_page.entries[0];
    assert!(first_hist.after_bytes >= large_memory.len() as u64);

    let mem_detail: BotMemoryHistoryEntry = serde_json::from_value(
        client
            .request(RemoteCommand::BotGetMemoryHistoryDetail {
                bot_id: created_bot.bot.id.clone(),
                history_id: first_hist.id,
            })
            .await
            .expect("BotGetMemoryHistoryDetail L2"),
    )
    .unwrap();
    assert!(mem_detail.after_text.contains("prefer small diffs"));

    let bot_file_chunk1: RemoteBotFilePayload = serde_json::from_value(
        client
            .request(RemoteCommand::BotReadFile {
                bot_id: created_bot.bot.id.clone(),
                file: RemoteBotFileKind::Memory,
                offset_bytes: Some(0),
                max_bytes: Some(1024),
            })
            .await
            .expect("chunked BotReadFile page 1"),
    )
    .unwrap();
    assert!(bot_file_chunk1.truncated);
    let next_off = bot_file_chunk1
        .next_offset_bytes
        .expect("next_offset_bytes on truncated chunk");

    let bot_file_chunk2: RemoteBotFilePayload = serde_json::from_value(
        client
            .request(RemoteCommand::BotReadFile {
                bot_id: created_bot.bot.id.clone(),
                file: RemoteBotFileKind::Memory,
                offset_bytes: Some(next_off),
                max_bytes: Some(4096),
            })
            .await
            .expect("chunked BotReadFile page 2"),
    )
    .unwrap();
    assert!(!bot_file_chunk2.truncated);
    assert_eq!(
        format!("{}{}", bot_file_chunk1.content, bot_file_chunk2.content),
        large_memory
    );

    let runs_page: RemoteBotRunsPage = serde_json::from_value(
        client
            .request(RemoteCommand::BotListRuns {
                bot_id: created_bot.bot.id.clone(),
                automation_id: None,
                before_created_at_ms: None,
                limit: Some(10),
            })
            .await
            .expect("BotListRuns"),
    )
    .unwrap();
    assert!(!runs_page.runs.is_empty());

    drop(client);
    env.host.shutdown();
    scheduler.shutdown().await;
    bot_service.shutdown().await;
}

#[tokio::test]
async fn relay_discovery_and_direct_mutual_pairing_e2e() {
    use nmd_base::FieldUpdate;
    use nmd_relay_server::{AccessKeysSource, RelayServer, RelayServerConfig};
    use nmd_remote::{DirectPairTarget, fetch_relay_online_hosts, pair_direct_mutual};
    use nmd_remote_core::protocol::{RemoteHostConfigUpdate, RemoteRelayHint};
    use sha2::{Digest, Sha256};
    use tokio::time::sleep;

    const ACCESS_KEY: &str = "direct-pair-e2e-secret-access-key-0123456789";

    let key_hash = hex::encode(Sha256::digest(ACCESS_KEY.as_bytes()));
    let access_keys_json = serde_json::json!({ "owner": key_hash }).to_string();

    let relay = RelayServer::bind(RelayServerConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        access_keys: AccessKeysSource::InlineJson(access_keys_json),
        ticket_secret: Some("direct-pair-e2e-ticket".to_string()),
        cors_origins: None,
        trusted_proxies: RelayServerConfig::default_trusted_proxies(),
        bindings_path: None,
        accept_timeout: Duration::from_secs(5),
        webtransport: None,
    })
    .await
    .expect("bind loopback relay server");

    let relay_url = format!("http://{}", relay.local_addr());

    let env_a = TestRemoteHost::start().await;
    let env_b = TestRemoteHost::start().await;

    let a_id = env_a.host.host_id();
    let b_id = env_b.host.host_id();

    // Configure both computers to connect to the same Relay with distinct names.
    for (env, name) in [(&env_a, "Mac Studio"), (&env_b, "Workstation PC")] {
        env.host
            .update_config(RemoteHostConfigUpdate {
                enabled: Some(true),
                device_name: Some(name.to_string()),
                lan_enabled: Some(true),
                lan_port: Some(free_loopback_port()),
                lan_announce: Some(false),
                relay_url: FieldUpdate::Set(relay_url.clone()),
                relay_access_key: FieldUpdate::Set(ACCESS_KEY.to_string()),
                ..RemoteHostConfigUpdate::default()
            })
            .await
            .expect("apply relay config");
    }

    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Wait for both hosts to register on GET /v4/hosts with display names & platform.
    let online = timeout(Duration::from_secs(5), async {
        loop {
            let list = fetch_relay_online_hosts(&http, &relay_url, ACCESS_KEY)
                .await
                .unwrap_or_default();

            if list.len() == 2 {
                return list;
            }

            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("both computers should appear on relay GET /v4/hosts");

    let found_b = online
        .iter()
        .find(|h| h.host_id == b_id)
        .expect("Host B discovered via relay");
    assert_eq!(found_b.name.as_deref(), Some("Workstation PC"));
    assert!(found_b.platform.is_some());

    let identity_a = ClientIdentityMeta {
        device_name: "Mac Studio".to_string(),
        platform: RemoteDevicePlatform::Macos,
        app_version: "3.9.0-test".to_string(),
    };

    let offer_a = env_a.host.build_host_offer().await;

    let relay_hint = RemoteRelayHint {
        url: relay_url.clone(),
        fallback_urls: Vec::new(),
        access_key: ACCESS_KEY.to_string(),
    };

    // 2. Host ID mismatch over LAN must still fail identity binding immediately.
    let b_lan = env_b.host.bound_lan_addr().unwrap().to_string();

    let wrong_target = DirectPairTarget {
        host_id: a_id.clone(),
        lan_addresses: vec![b_lan],
        relay: None,
    };

    let mismatch_err = pair_direct_mutual(
        &env_a.host.device_key(),
        &identity_a,
        offer_a.clone(),
        &wrong_target,
    )
    .await
    .unwrap_err();

    assert!(
        matches!(mismatch_err, RemoteTransportError::PairingRejected(_)),
        "expected PairingRejected on host_id mismatch, got {mismatch_err:?}"
    );

    // 3. Direct mutual pairing over Relay completes in one step and saves both sides.
    let target_b = DirectPairTarget {
        host_id: b_id.clone(),
        lan_addresses: Vec::new(),
        relay: Some(relay_hint.clone()),
    };

    let mut b_mutual_rx = env_b.host.subscribe_mutual_peers();

    let outcome = pair_direct_mutual(
        &env_a.host.device_key(),
        &identity_a,
        offer_a.clone(),
        &target_b,
    )
    .await
    .expect("direct mutual pairing should succeed");
    assert!(outcome.mutual_accepted);
    assert_eq!(outcome.outbound_host.host_id, b_id);
    assert_eq!(outcome.outbound_host.host_name, "Workstation PC");

    let mutual_peer_id = timeout(Duration::from_secs(3), b_mutual_rx.recv())
        .await
        .expect("host B mutual peer event timed out")
        .expect("mutual peer broadcast");
    assert_eq!(mutual_peer_id, a_id);

    // Verify Host B persisted Host A in both inbound paired devices and outbound peers.
    let b_inbound = env_b
        .db
        .read(|db| db.list_remote_paired_devices())
        .await
        .unwrap();
    assert!(b_inbound.iter().any(|d| d.device_id == a_id));

    let b_outbound = env_b
        .db
        .read(|db| db.list_remote_outbound_peers())
        .await
        .unwrap();
    assert!(b_outbound.iter().any(|p| p.host_id == a_id));

    env_a.host.shutdown();
    env_b.host.shutdown();
    relay.shutdown().await;
}

#[tokio::test]
async fn v4_large_streamed_blob_and_concurrent_read_rpcs() {
    let env = TestRemoteHost::start().await;
    let _chat = env
        .seed_workspace_and_chat("ws-v4", "V4 Repo", "V4 Remote Chat")
        .await;

    env.host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("V4 Host".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(47499),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    let pairing = env.host.start_pairing().await.unwrap();
    let (client_key, identity, client_store, paired_record) = env
        .pair_client([0x66u8; 32], "V4 Client", &pairing.pairing_uri)
        .await;

    let (client, mut events_rx) = TestRemoteHost::spawn_client(
        &paired_record,
        client_key,
        identity,
        client_store,
        NetworkPreference::Auto,
    );

    wait_client_state(
        &mut events_rx,
        |st| {
            matches!(st, HostConnectionState::Online { path } if *path == RemoteConnectionPath::Lan)
        },
        "v4 client reached online",
    )
    .await;

    // 1. Upload & download a 1.5 MiB PNG blob (exceeds 1 MiB default stream credit window,
    //    verifying StreamWindowUpdate credit refills on both upload and download over stream > 0).
    let mut large_blob: Vec<u8> = (0usize..(1536 * 1024))
        .map(|i| ((i.wrapping_mul(31)) ^ (i >> 7)) as u8)
        .collect();
    large_blob[..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
    let uploaded = client
        .upload_blob("image/png".to_string(), large_blob.clone())
        .await
        .expect("large streamed blob upload should succeed");
    assert_eq!(uploaded.byte_length, large_blob.len() as u64);

    let (downloaded, meta) = client
        .download_blob(uploaded.blob_id)
        .await
        .expect("large streamed blob download should succeed");
    assert_eq!(meta.byte_length, large_blob.len() as u64);
    assert_eq!(downloaded, large_blob);

    // 2. Dispatch concurrent read-only RPCs in parallel over a single connection.
    let (r_ping, r_info, r_ws, r_chats, r_diag) = tokio::join!(
        client.request(RemoteCommand::Ping),
        client.request(RemoteCommand::HostInfo),
        client.request(RemoteCommand::WorkspaceList),
        client.request(RemoteCommand::ChatList {
            workspace_id: None,
            include_closed: false,
            include_archived: false,
            before_updated_at_ms: None,
            limit: None,
        }),
        client.request(RemoteCommand::WorkbenchDiagnostics),
    );

    assert!(r_ping.is_ok());
    assert!(r_info.is_ok());
    assert!(r_ws.is_ok());
    assert!(r_chats.is_ok());
    assert!(r_diag.is_ok());

    client.shutdown();
    env.host.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v4_l1_l2_transcript_details_bot_details_and_fs_paging() {
    use nmd_base::id::{ToolCallId, TranscriptItemId};
    use nmd_bot::{BotRuntimeService, BotServiceConfig};
    use nmd_protocol::bot::{BotAutomationSchedule, BotAutomationTargetMode};
    use nmd_protocol::chat::{
        ThoughtItem, ToolCallItem, ToolCallStatus, ToolCallType, ToolDiff, ToolDiffChangeType,
        TranscriptItem,
    };
    use nmd_remote_core::protocol::{
        RemoteAttachResult, RemoteBotAutomationSummary, RemoteBotDetailPayload, RemoteBotSummary,
        RemoteFsReadTextPayload, RemoteItemDetailField, RemoteProviderModelsPayload,
        RemoteTranscriptItemDetail,
    };
    use nmd_remote_core::{ChatViewReplica, GroupedRow, group_transcript};

    let env = TestRemoteHost::start().await;
    let chat = env
        .seed_workspace_and_chat("ws-l1l2", "L1L2 Repo", "L1L2 Chat")
        .await;
    let ws_id = chat.workspace_id.clone();
    let provider_id = chat.provider_id.clone().unwrap();

    // Seed a chat with a large ToolCall (input, output, large diff) and a large settled Thought.
    let big_input = format!("{{\"payload\":\"{}\"}}", "i".repeat(4_000));
    let big_output = "stdout line with verbose build output\n".repeat(250);
    let big_thought = "deep chain of reasoning step\n".repeat(80);
    let old_file: String = (1..=100).map(|n| format!("old_line_{n}\n")).collect();
    let new_file: String = (1..=100)
        .map(|n| format!("new_line_{n}_modified_content\n"))
        .collect();

    let tool_id = TranscriptItemId::from("tc-l1l2");
    let thought_id = TranscriptItemId::from("th-l1l2");

    let items = [
        TranscriptItem::Thought(Box::new(ThoughtItem {
            id: thought_id.clone(),
            turn: 1,
            text: big_thought.clone(),
            text_bytes: None,
            text_omitted: false,
            streaming: false,
            created_at_ms: 1_000,
        })),
        TranscriptItem::ToolCall(Arc::new(ToolCallItem {
            id: tool_id.clone(),
            turn: 1,
            tool_call_id: ToolCallId::from("call-l1l2"),
            name: "edit_file".to_string(),
            title: "Edit src/big.rs".to_string(),
            tool_type: ToolCallType::Edit,
            status: ToolCallStatus::Completed,
            locations: Vec::new(),
            diffs: Some(vec![ToolDiff {
                path: "src/big.rs".to_string(),
                old_text: Some(old_file.clone()),
                new_text: new_file.clone(),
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
            created_at_ms: 1_100,
        })),
    ];

    let chat_id_db = chat.chat_id.clone();

    env.db
        .write(move |db| {
            for (seq, item) in items.iter().enumerate() {
                db.upsert_transcript_item(&chat_id_db, seq, item)?;
            }
            Ok(())
        })
        .await
        .unwrap();

    let bot_service = BotRuntimeService::start(BotServiceConfig {
        db: env.db.clone(),
        chat_runtime: Arc::clone(&env.runtime),
        bots_root: env.dir.path().join("bots-l1l2"),
    })
    .await
    .unwrap();
    env.host.set_bot_service(Some(bot_service));

    let port = free_loopback_port();

    env.host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("L1L2 Host".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(port),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

    let pairing = env.host.start_pairing().await.unwrap();
    let (client_key, identity, client_store, paired_record) = env
        .pair_client([0x7Au8; 32], "L1L2 Client", &pairing.pairing_uri)
        .await;

    let (client, mut events_rx) = TestRemoteHost::spawn_client(
        &paired_record,
        client_key,
        identity,
        client_store,
        NetworkPreference::LanOnly,
    );

    wait_client_state(
        &mut events_rx,
        |st| {
            matches!(st, HostConnectionState::Online { path } if *path == RemoteConnectionPath::Lan)
        },
        "l1l2 client online",
    )
    .await;

    // 1. ChatAttach returns compacted L1 snapshot while preserving exact TurnDiffRollup counts.
    let attach: RemoteAttachResult = serde_json::from_value(
        client
            .request(RemoteCommand::ChatAttach {
                chat_id: chat.chat_id.clone(),
                since_revision: None,
                page_size: Some(40),
            })
            .await
            .unwrap(),
    )
    .unwrap();

    let RemoteAttachResult::Snapshot { snapshot } = attach else {
        panic!("expected snapshot on first attach");
    };

    let mut replica = ChatViewReplica::from_snapshot(*snapshot);

    let rows = group_transcript(replica.items(), None);

    let rollup = rows
        .iter()
        .find_map(|row| match row {
            GroupedRow::TurnDiffRollup(r) => Some(r),
            _ => None,
        })
        .expect("TurnDiffRollup present from L1 metadata");
    assert_eq!(rollup.total_added, 100);
    assert_eq!(rollup.total_deleted, 100);
    assert_eq!(rollup.files[0].item_id.as_ref(), Some(&tool_id));
    assert!(rollup.files[0].diff.detail_omitted);

    let TranscriptItem::Thought(l1_thought) = &replica.items()[0] else {
        panic!("expected thought");
    };

    assert!(l1_thought.text_omitted);
    assert_eq!(l1_thought.text_bytes, Some(big_thought.len() as u64));

    let TranscriptItem::ToolCall(l1_tool) = &replica.items()[1] else {
        panic!("expected tool call");
    };

    assert!(l1_tool.input_omitted);
    assert!(l1_tool.output_omitted);

    // 2. L2 ChatGetItemDetails merges thought + tool input/output into the replica.
    let details: Vec<RemoteTranscriptItemDetail> = serde_json::from_value(
        client
            .request(RemoteCommand::ChatGetItemDetails {
                chat_id: chat.chat_id.clone(),
                item_ids: vec![thought_id.clone(), tool_id.clone()],
                fields: vec![
                    RemoteItemDetailField::Thought,
                    RemoteItemDetailField::Input,
                    RemoteItemDetailField::Output,
                ],
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(details.len(), 2);
    assert!(replica.merge_item_details(&details));

    let TranscriptItem::Thought(h_thought) = &replica.items()[0] else {
        panic!("expected thought");
    };

    assert!(!h_thought.text_omitted);
    assert_eq!(h_thought.text, big_thought);

    let TranscriptItem::ToolCall(h_tool) = &replica.items()[1] else {
        panic!("expected tool call");
    };

    assert!(!h_tool.input_omitted);
    assert!(!h_tool.output_omitted);
    assert_eq!(h_tool.input_text.as_deref(), Some(big_input.as_str()));
    assert_eq!(h_tool.output_text.as_deref(), Some(big_output.as_str()));

    // 3. L2 ChatGetToolDiff returns precomputed hunks without raw texts by default, and merges into replica.
    let l2_diff: ToolDiff = serde_json::from_value(
        client
            .request(RemoteCommand::ChatGetToolDiff {
                chat_id: chat.chat_id.clone(),
                item_id: tool_id.clone(),
                path: "src/big.rs".to_string(),
                include_full_texts: false,
            })
            .await
            .unwrap(),
    )
    .unwrap();

    assert!(!l2_diff.detail_omitted);
    assert!(l2_diff.old_text.is_none());
    assert!(l2_diff.new_text.is_empty());
    assert!(!l2_diff.precomputed.as_ref().unwrap().hunks.is_empty());
    assert!(replica.merge_tool_diff(&tool_id, l2_diff));

    // 4. L2 ProviderGetModels succeeds.
    let models_payload: RemoteProviderModelsPayload = serde_json::from_value(
        client
            .request(RemoteCommand::ProviderGetModels {
                provider_id: Some(provider_id.clone()),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(models_payload.models.contains_key(&provider_id));

    // 5. Bot L1 BotGetDetail omits automation prompt; L2 BotGetAutomationDetail returns full prompt.
    let bot: RemoteBotSummary = serde_json::from_value(
        client
            .request(RemoteCommand::BotCreate {
                name: "L2 Bot".to_string(),
                provider_id,
                description: None,
                model_override: None,
                thought_level_override: None,
                permission_mode: None,
                avatar_emoji: None,
                avatar_color: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();

    let created_auto: RemoteBotAutomationSummary = serde_json::from_value(
        client
            .request(RemoteCommand::BotAutomationUpsert {
                automation_id: None,
                bot_id: bot.bot_id.clone(),
                name: "Nightly Audit".to_string(),
                prompt: "Run full security audit and report regressions.".to_string(),
                schedule: BotAutomationSchedule::Hourly { minute: 15 },
                timezone: Some("UTC".to_string()),
                target_mode: Some(BotAutomationTargetMode::HomeChat),
                precheck: None,
                pipeline: None,
                clear_precheck: false,
                clear_pipeline: false,
                enabled: Some(true),
                missed_run_grace_ms: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();

    let l1_bot: RemoteBotDetailPayload = serde_json::from_value(
        client
            .request(RemoteCommand::BotGetDetail {
                bot_id: bot.bot_id.clone(),
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(l1_bot.automations.len(), 1);
    assert!(l1_bot.automations[0].detail_omitted);
    assert!(l1_bot.automations[0].prompt.is_empty());

    let l2_auto: RemoteBotAutomationSummary = serde_json::from_value(
        client
            .request(RemoteCommand::BotGetAutomationDetail {
                automation_id: created_auto.automation_id,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(!l2_auto.detail_omitted);
    assert_eq!(
        l2_auto.prompt,
        "Run full security audit and report regressions."
    );

    // 6. FsReadText offsetBytes paging reassembles multi-byte UTF-8 file cleanly.
    let utf8_body = "你好世界-remote-v4-chunking\n".repeat(40);
    fs::write(env.dir.path().join("paged.txt"), &utf8_body).unwrap();

    let mut offset = 0u64;
    let mut assembled = String::new();
    let mut chunks = 0usize;

    loop {
        let page: RemoteFsReadTextPayload = serde_json::from_value(
            client
                .request(RemoteCommand::FsReadText {
                    workspace_id: ws_id.clone(),
                    relative_path: "paged.txt".to_string(),
                    max_bytes: Some(256),
                    offset_bytes: Some(offset),
                })
                .await
                .unwrap(),
        )
        .unwrap();

        assert_eq!(page.offset_bytes, offset);
        assembled.push_str(&page.text);
        chunks += 1;

        match page.next_offset_bytes {
            Some(next) => offset = next,
            None => break,
        }
    }

    assert!(chunks >= 3);
    assert_eq!(assembled, utf8_body);

    client.shutdown();
    env.host.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v4_ms3_initial_attach_session_resume_and_vps_webtransport_relay() {
    use nmd_remote_core::protocol::{RemoteAttachResult, RemoteInitialChatAttach};

    const ACCESS_KEY: &str = "ms3-e2e-relay-access-key-0123456789abcdef0123456789";

    let keys_json = format!(r#"{{"alice":"{}"}}"#, sha256_hex(ACCESS_KEY.as_bytes()));

    let relay = RelayServer::bind(RelayServerConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        access_keys: AccessKeysSource::InlineJson(keys_json),
        ticket_secret: Some("ms3-e2e-ticket".to_string()),
        cors_origins: Some("https://nmd.f32.io".to_string()),
        trusted_proxies: RelayServerConfig::default_trusted_proxies(),
        bindings_path: None,
        accept_timeout: Duration::from_secs(5),
        webtransport: Some(RelayWebTransportConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            tls: RelayWebTransportTls::SelfSigned {
                subject_alt_names: vec!["localhost".to_string(), "127.0.0.1".to_string()],
            },
        }),
    })
    .await
    .expect("bind MS3 relay server with webtransport");

    let relay_url = format!("http://{}", relay.local_addr());
    let wt_addr = relay.wt_local_addr().expect("relay wt addr");
    let wt_hash = relay
        .wt_cert_sha256_b64url()
        .expect("relay wt hash")
        .to_string();

    let env = TestRemoteHost::start().await;
    let chat = env
        .seed_workspace_and_chat("ws-ms3", "MS3 Repo", "MS3 Chat")
        .await;

    // Configure host to connect to the relay (which also opens its warm standby socket).
    env.host
        .update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("MS3 Studio".to_string()),
            relay_url: FieldUpdate::Set(relay_url.clone()),
            relay_access_key: FieldUpdate::Set(ACCESS_KEY.to_string()),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .expect("configure relay");

    timeout(Duration::from_secs(5), async {
        loop {
            if env.host.status().await.relay.status == RemoteRelayStatus::Connected {
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("host connected to relay");

    // Allow host warm standby registration to complete.
    sleep(Duration::from_millis(120)).await;

    // 1. Pair client over Relay, then connect with piggybacked initial_attach in msg1.
    let pairing = env.host.start_pairing().await.unwrap();
    let (client_key, identity, store, mut record) = env
        .pair_client([0x31u8; 32], "MS3 iPhone", &pairing.pairing_uri)
        .await;
    record.lan_addresses.clear();
    record.lan_wss_urls.clear();
    store.upsert(record.clone()).unwrap();

    // Start in LanOnly with no LAN addresses so we can set initial_attach deterministically before
    // switching to RelayOnly.
    let (client, mut events) = TestRemoteHost::spawn_client(
        &record,
        client_key,
        identity,
        Arc::clone(&store),
        NetworkPreference::LanOnly,
    );

    client.set_initial_attach(Some(RemoteInitialChatAttach {
        chat_id: chat.chat_id.clone(),
        since_revision: None,
        page_size: Some(40),
    }));

    client.set_network_preference(NetworkPreference::RelayOnly);
    client.retry_now();

    // Expect both HostReady and InitialChatAttached in the first burst without calling ChatAttach.
    let (mut saw_ready, mut saw_initial_attach) = (false, false);

    timeout(Duration::from_secs(5), async {
        while !(saw_ready && saw_initial_attach) {
            if let Ok(ClientHostEvent::RemoteEvent { event, .. }) = events.recv().await {
                match *event {
                    RemoteEvent::HostReady { .. } => saw_ready = true,
                    RemoteEvent::InitialChatAttached { chat_id, result } => {
                        assert_eq!(chat_id, chat.chat_id);
                        assert!(matches!(*result, RemoteAttachResult::Snapshot { .. }));
                        saw_initial_attach = true;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("should receive HostReady and InitialChatAttached in first burst");

    let cursor_before = client
        .resume_cursor()
        .expect("session resume cursor tracked");
    assert!(!cursor_before.session_id.is_empty());
    assert!(cursor_before.last_acked_seq >= 2);

    // 2. Simulate brief client disconnect while host emits an event.
    client.set_foreground(false);
    client.set_network_preference(NetworkPreference::LanOnly);

    timeout(Duration::from_secs(3), async {
        loop {
            let active_conns: u32 = env
                .host
                .status()
                .await
                .paired_devices
                .iter()
                .map(|d| d.active_connections)
                .sum();

            if active_conns == 0 {
                break;
            }

            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("host should observe client disconnect and park session");

    // Host renames while the client is transiently disconnected; parked session buffers the event.
    env.host
        .update_config(RemoteHostConfigUpdate {
            device_name: Some("MS3 Studio Renamed".to_string()),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .expect("rename host while parked");

    // Reconnect within the 45s resume window.
    client.set_network_preference(NetworkPreference::RelayOnly);
    client.set_foreground(true);
    client.retry_now();

    let (mut saw_resumed, mut saw_replayed_rename, mut saw_redundant_ready) = (false, false, false);

    timeout(Duration::from_secs(5), async {
        while !(saw_resumed && saw_replayed_rename) {
            match events.recv().await {
                Ok(ClientHostEvent::SessionResumed { .. }) => saw_resumed = true,
                Ok(ClientHostEvent::RemoteEvent { event, .. }) => match *event {
                    RemoteEvent::HostRenamed { host_name } if host_name == "MS3 Studio Renamed" => {
                        saw_replayed_rename = true;
                    }
                    RemoteEvent::HostReady { .. } => {
                        saw_redundant_ready = true;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    })
    .await
    .expect("client should resume session and receive missed HostRenamed replay");

    assert!(
        !saw_redundant_ready,
        "resumed session must skip redundant HostReady"
    );
    let cursor_after = client.resume_cursor().expect("resume cursor preserved");
    assert_eq!(cursor_after.session_id, cursor_before.session_id);
    assert!(cursor_after.last_acked_seq > cursor_before.last_acked_seq);

    client.shutdown();

    // 3. Connect a second client directly through the VPS Relay WebTransport/QUIC listener.
    let pairing2 = env.host.start_pairing().await.unwrap();
    let wt_dir = tempdir().unwrap();
    let wt_secrets =
        ClientSecretStore::open_with_key(wt_dir.path().to_path_buf(), [0x32u8; 32]).unwrap();
    let store2 = Arc::new(PairedHostStore::open(wt_secrets).unwrap());
    let wt_client_key = store2.load_or_create_device_key().unwrap();

    let wt_identity = ClientIdentityMeta {
        device_name: "MS3 QUIC Client".to_string(),
        platform: RemoteDevicePlatform::Macos,
        app_version: "4.0.0".to_string(),
    };

    let mut record2 = pair_with_uri(&wt_client_key, &wt_identity, &pairing2.pairing_uri)
        .await
        .expect("pair second client");

    // Clear WS relay URLs so only the VPS Relay WebTransport/QUIC candidate can succeed.
    record2.lan_addresses.clear();
    record2.lan_wss_urls.clear();

    record2.relay = Some(RemoteRelayHint {
        url: String::new(),
        access_key: ACCESS_KEY.to_string(),
        fallback_urls: Vec::new(),
    });

    store2.upsert(record2.clone()).unwrap();

    let (wt_client, mut wt_events) = TestRemoteHost::spawn_client(
        &record2,
        wt_client_key,
        wt_identity,
        Arc::clone(&store2),
        NetworkPreference::LanOnly,
    );

    wt_client.set_relay_webtransport_endpoint(Some(RelayWebTransportEndpoint {
        url: format!("https://127.0.0.1:{}", wt_addr.port()),
        cert_hashes_b64url: vec![wt_hash],
    }));
    wt_client.set_network_preference(NetworkPreference::RelayOnly);
    wt_client.retry_now();

    wait_client_state(
        &mut wt_events,
        |s| {
            matches!(
                s,
                HostConnectionState::Online {
                    path: RemoteConnectionPath::Relay
                }
            )
        },
        "client online over VPS Relay WebTransport QUIC",
    )
    .await;

    let ping_res = wt_client
        .request(RemoteCommand::Ping)
        .await
        .expect("Ping over VPS Relay WebTransport QUIC");
    assert_eq!(ping_res["ok"].as_bool(), Some(true));

    wt_client.shutdown();
    env.host.shutdown();
    relay.shutdown().await;
}

#[tokio::test]
async fn v4_vps_quic_zero_rtt_and_single_connection_multiplexing() {
    use nmd_base::FieldUpdate;
    use nmd_relay_server::{
        AccessKeysSource, RelayServer, RelayServerConfig, RelayWebTransportConfig,
        RelayWebTransportTls,
    };
    use nmd_remote::RelayQuicMuxPool;
    use nmd_remote_core::protocol::{RemoteHostConfigUpdate, RemoteRelayHint};
    use sha2::{Digest, Sha256};

    const ACCESS_KEY: &str = "quic-0rtt-mux-key";

    let key_hash = hex::encode(Sha256::digest(ACCESS_KEY.as_bytes()));
    let keys_json = serde_json::json!({ "owner": key_hash }).to_string();

    let relay = RelayServer::bind(RelayServerConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        access_keys: AccessKeysSource::InlineJson(keys_json),
        ticket_secret: Some("quic-mux-ticket".to_string()),
        cors_origins: Some("https://nmd.f32.io".to_string()),
        trusted_proxies: RelayServerConfig::default_trusted_proxies(),
        bindings_path: None,
        accept_timeout: Duration::from_secs(5),
        webtransport: Some(RelayWebTransportConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            tls: RelayWebTransportTls::SelfSigned {
                subject_alt_names: vec!["localhost".to_string(), "127.0.0.1".to_string()],
            },
        }),
    })
    .await
    .expect("start dual-ALPN QUIC VPS relay");

    let relay_url = format!("http://{}", relay.local_addr());
    let wt_addr = relay.wt_local_addr().expect("QUIC listener bound");
    let wt_hash = relay
        .wt_cert_sha256_b64url()
        .expect("self-signed QUIC cert hash")
        .to_string();

    // 1. Start two independent hosts attached to the same VPS Relay.
    let env_a = TestRemoteHost::start().await;
    let env_b = TestRemoteHost::start().await;

    for (env, name) in [(&env_a, "Mux Host Alpha"), (&env_b, "Mux Host Beta")] {
        env.host
            .update_config(RemoteHostConfigUpdate {
                enabled: Some(true),
                device_name: Some(name.to_string()),
                lan_enabled: Some(true),
                lan_port: Some(free_loopback_port()),
                lan_announce: Some(false),
                relay_url: FieldUpdate::Set(relay_url.clone()),
                relay_access_key: FieldUpdate::Set(ACCESS_KEY.to_string()),
                ..RemoteHostConfigUpdate::default()
            })
            .await
            .expect("attach host to VPS relay");

        timeout(Duration::from_secs(5), async {
            loop {
                if env.host.status().await.relay.status == RemoteRelayStatus::Connected {
                    break;
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("host connected to VPS relay");
    }

    sleep(Duration::from_millis(120)).await;

    // 2. Pair a single client device with BOTH Host A and Host B and share one RelayQuicMuxPool.
    let client_dir = tempdir().unwrap();
    let secrets =
        ClientSecretStore::open_with_key(client_dir.path().to_path_buf(), [0x55u8; 32]).unwrap();
    let store = Arc::new(PairedHostStore::open(secrets).unwrap());
    let client_key = store.load_or_create_device_key().unwrap();

    let identity = ClientIdentityMeta {
        device_name: "Mux Client".to_string(),
        platform: RemoteDevicePlatform::Macos,
        app_version: "4.0.0".to_string(),
    };

    let pairing_a = env_a.host.start_pairing().await.unwrap();
    let pairing_b = env_b.host.start_pairing().await.unwrap();

    let mut rec_a = pair_with_uri(&client_key, &identity, &pairing_a.pairing_uri)
        .await
        .expect("pair host A");
    let mut rec_b = pair_with_uri(&client_key, &identity, &pairing_b.pairing_uri)
        .await
        .expect("pair host B");

    // Clear LAN and WS relay URLs so both clients can ONLY connect via the VPS QUIC endpoint.
    for rec in [&mut rec_a, &mut rec_b] {
        rec.lan_addresses.clear();
        rec.lan_wss_urls.clear();

        rec.relay = Some(RemoteRelayHint {
            url: String::new(),
            access_key: ACCESS_KEY.to_string(),
            fallback_urls: Vec::new(),
        });

        store.upsert(rec.clone()).unwrap();
    }

    let shared_pool = RelayQuicMuxPool::spawn();
    let wt_endpoint = RelayWebTransportEndpoint {
        url: format!("https://127.0.0.1:{}", wt_addr.port()),
        cert_hashes_b64url: vec![wt_hash],
    };

    let (client_a, mut events_a) = TestRemoteHost::spawn_client(
        &rec_a,
        client_key.clone(),
        identity.clone(),
        Arc::clone(&store),
        NetworkPreference::LanOnly,
    );
    client_a.set_relay_quic_mux_pool(Some(shared_pool.clone()));
    client_a.set_relay_webtransport_endpoint(Some(wt_endpoint.clone()));
    client_a.set_network_preference(NetworkPreference::RelayOnly);
    client_a.retry_now();

    wait_client_state(
        &mut events_a,
        |s| {
            matches!(
                s,
                HostConnectionState::Online {
                    path: RemoteConnectionPath::Relay
                }
            )
        },
        "client A online over native QUIC mux",
    )
    .await;

    let ping_a = client_a.request(RemoteCommand::Ping).await.expect("Ping A");
    assert_eq!(ping_a["ok"].as_bool(), Some(true));

    // 3. Connect client B over the SAME shared pool -> must reuse the single QUIC connection!
    let (client_b, mut events_b) = TestRemoteHost::spawn_client(
        &rec_b,
        client_key,
        identity,
        Arc::clone(&store),
        NetworkPreference::LanOnly,
    );
    client_b.set_relay_quic_mux_pool(Some(shared_pool.clone()));
    client_b.set_relay_webtransport_endpoint(Some(wt_endpoint));
    client_b.set_network_preference(NetworkPreference::RelayOnly);
    client_b.retry_now();

    wait_client_state(
        &mut events_b,
        |s| {
            matches!(
                s,
                HostConnectionState::Online {
                    path: RemoteConnectionPath::Relay
                }
            )
        },
        "client B online over reused QUIC mux connection",
    )
    .await;

    let (res_a, res_b) = tokio::try_join!(
        client_a.request(RemoteCommand::Ping),
        client_b.request(RemoteCommand::Ping),
    )
    .expect("concurrent RPCs to Host A and Host B over single shared QUIC connection");
    assert_eq!(res_a["ok"].as_bool(), Some(true));
    assert_eq!(res_b["ok"].as_bool(), Some(true));

    let stats_mux = shared_pool.stats();
    assert_eq!(
        stats_mux.connections_established, 1,
        "Host A and Host B must multiplex over a single Client<->Relay QUIC connection: {stats_mux:?}"
    );
    assert!(
        stats_mux.reused_connection_streams >= 1,
        "Host B must reuse the existing QUIC connection without a new handshake: {stats_mux:?}"
    );
    assert!(stats_mux.streams_opened >= 2);

    // 4. Drop the underlying QUIC transport (preserving cached TLS 1.3 session tickets) and
    // reconnect client A to verify real QUIC 0-RTT Early Data acceptance end-to-end.
    sleep(Duration::from_millis(80)).await;
    client_b.shutdown();
    shared_pool.drop_active_connections().await;

    wait_client_state(
        &mut events_a,
        |s| !matches!(s, HostConnectionState::Online { .. }),
        "client A observes QUIC transport reset",
    )
    .await;

    client_a.retry_now();

    wait_client_state(
        &mut events_a,
        |s| {
            matches!(
                s,
                HostConnectionState::Online {
                    path: RemoteConnectionPath::Relay
                }
            )
        },
        "client A reconnected via QUIC 0-RTT",
    )
    .await;

    let ping_after_0rtt = client_a
        .request(RemoteCommand::Ping)
        .await
        .expect("Ping A after QUIC 0-RTT reconnect");
    assert_eq!(ping_after_0rtt["ok"].as_bool(), Some(true));

    // Wait briefly for the async ZeroRttAccepted future to record acceptance.
    timeout(Duration::from_secs(2), async {
        loop {
            if shared_pool.stats().zero_rtt_accepted >= 1 {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("VPS Relay must accept TLS 1.3 QUIC 0-RTT Early Data on reconnect");

    let stats_0rtt = shared_pool.stats();
    assert!(stats_0rtt.zero_rtt_attempts >= 1, "{stats_0rtt:?}");
    assert!(stats_0rtt.zero_rtt_accepted >= 1, "{stats_0rtt:?}");

    client_a.shutdown();
    env_a.host.shutdown();
    env_b.host.shutdown();
    relay.shutdown().await;
}
