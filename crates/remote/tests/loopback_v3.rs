#![cfg(all(feature = "host", feature = "client"))]

use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::sync::Arc;
use std::time::Duration;

use nmd_base::FieldPatch;
use nmd_base::id::WorkspaceId;
use nmd_chat::runtime::{ChatRuntime, ChatRuntimeConfig};
use nmd_protocol::workspace::WorkspaceType;
use nmd_remote::{
    ClientHostEvent, ClientIdentityMeta, ClientSecretStore, HostConnectionState, NetworkPreference,
    PairedHostStore, RemoteHostClient, RemoteHostService, pair_with_uri,
};
use nmd_remote_core::protocol::{
    RemoteCommand, RemoteConnectionPath, RemoteDevicePlatform, RemoteHostConfigPatch,
    RemoteHostInfo,
};
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::records::WorkspaceConfig;
use tempfile::tempdir;
use tokio::sync::broadcast;
use tokio::time::{sleep, timeout};

#[tokio::test]
async fn end_to_end_v3_pairing_rpc_blobs_html_and_revocation() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).unwrap());
    let html_renders = Arc::new(HtmlRenderStore::open(dir.path().join("html")).unwrap());

    let runtime = ChatRuntime::start(ChatRuntimeConfig::new(
        db,
        Arc::clone(&blobs),
        Arc::clone(&html_renders),
    ))
    .await
    .unwrap();

    let providers = runtime.ensure_default_providers().await.unwrap();
    let provider = providers.first().cloned().unwrap();

    let workspace = WorkspaceConfig {
        id: WorkspaceId::from("ws-1"),
        name: "Demo Repo".to_string(),
        root_path: dir.path().to_string_lossy().into_owned(),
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

    runtime.upsert_workspace(&workspace, Some(0)).await.unwrap();

    let chat = runtime
        .create_local_chat(
            &workspace.id,
            &provider,
            workspace.root_path.clone(),
            Some("Test Remote Chat".to_string()),
        )
        .await
        .unwrap();

    // Start host bound to loopback on test port with mDNS disabled.
    let host = RemoteHostService::start_with_options(
        Arc::clone(&runtime),
        "3.0.0-test".to_string(),
        Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        false,
    )
    .await
    .unwrap();

    let status = host
        .update_config(RemoteHostConfigPatch {
            enabled: Some(true),
            device_name: Some("Loopback Mac".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(47491),
            lan_announce: Some(false),
            ..RemoteHostConfigPatch::default()
        })
        .await
        .unwrap();

    assert!(status.enabled);
    assert_eq!(status.lan_addresses.len(), 1);

    let pairing = host.start_pairing().await.unwrap();

    assert!(pairing.pairing_uri.starts_with("nmd://pair?v=3&"));

    // Client pairs using `nmd://pair?v=3&...`.
    let client_secrets =
        ClientSecretStore::open_with_key(dir.path().join("mobile"), [0x55u8; 32]).unwrap();

    let client_store = Arc::new(PairedHostStore::open(client_secrets).unwrap());
    let client_key = client_store.load_or_create_device_key().unwrap();

    let identity = ClientIdentityMeta {
        device_name: "Test iPhone".to_string(),
        platform: RemoteDevicePlatform::Ios,
        app_version: "3.0.0".to_string(),
    };

    let paired_record = pair_with_uri(&client_key, &identity, &pairing.pairing_uri)
        .await
        .unwrap();

    assert_eq!(paired_record.host_id, host.host_id());
    assert_eq!(paired_record.host_name, "Loopback Mac");

    client_store.upsert(paired_record.clone()).unwrap();

    // Connect persistent client and wait for Online over LAN.
    let (events_tx, mut events_rx) = broadcast::channel(64);

    let client = RemoteHostClient::spawn(
        paired_record.host_id.clone(),
        client_key.clone(),
        identity,
        Arc::clone(&client_store),
        NetworkPreference::Auto,
        events_tx,
    );

    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(ClientHostEvent::StateChanged {
                state: HostConnectionState::Online { path },
                ..
            }) = events_rx.recv().await
            {
                assert_eq!(path, RemoteConnectionPath::Lan);

                break;
            }
        }
    })
    .await
    .expect("client reached online");

    // Verify HostInfo RPC returns workspace, providers (without secrets), and chat.
    let info_val = client.request(RemoteCommand::HostInfo).await.unwrap();
    let info: RemoteHostInfo = serde_json::from_value(info_val).unwrap();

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
        runtime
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
    let html_ref = html_renders.put("<h1>Hello v3</h1>").unwrap();

    let (html_bytes, html_meta) = client
        .download_html_render(html_ref.render_id)
        .await
        .unwrap();

    assert_eq!(String::from_utf8(html_bytes).unwrap(), "<h1>Hello v3</h1>");
    assert!(html_meta.media_type.contains("text/html"));

    // Revoke device on host and assert client disconnects with Refused.
    assert!(host.revoke_device(&client_key.device_id()).await.unwrap());

    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(ClientHostEvent::StateChanged {
                state: HostConnectionState::Refused,
                ..
            }) = events_rx.recv().await
            {
                break;
            }
        }
    })
    .await
    .expect("client observed revocation");

    client.shutdown();
    host.shutdown();
}

async fn wt_send_msg(send: &mut wtransport::SendStream, payload: &[u8]) {
    let len = (payload.len() as u32).to_le_bytes();

    send.write_all(&len).await.unwrap();
    send.write_all(payload).await.unwrap();
}

async fn wt_recv_msg(recv: &mut wtransport::RecvStream) -> Vec<u8> {
    let mut len_buf = [0u8; 4];

    recv.read_exact(&mut len_buf).await.unwrap();

    let len = u32::from_le_bytes(len_buf) as usize;

    let mut buf = vec![0u8; len];

    recv.read_exact(&mut buf).await.unwrap();

    buf
}

#[tokio::test]
async fn end_to_end_v3_lan_webtransport_cert_hash_pairing_and_rpc() {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use nmd_remote_core::protocol::{
        REMOTE_PROTOCOL_MAJOR, RemoteClientHello, RemoteControlMessage, RemoteEvent,
        RemoteHostHello, RemoteResponseResult,
    };
    use nmd_remote_core::{
        DeviceKey, FrameReassembler, FrameType, NoiseHandshake, PairingUri, Preface,
        build_noise_prologue, decode_frame, encode_frames,
    };
    use wtransport::tls::Sha256Digest;
    use wtransport::{ClientConfig, Endpoint};

    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).unwrap());
    let html_renders = Arc::new(HtmlRenderStore::open(dir.path().join("html")).unwrap());

    let runtime = ChatRuntime::start(ChatRuntimeConfig::new(
        db,
        Arc::clone(&blobs),
        Arc::clone(&html_renders),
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

    let status = host
        .update_config(RemoteHostConfigPatch {
            enabled: Some(true),
            device_name: Some("WT Host".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(47471),
            ..RemoteHostConfigPatch::default()
        })
        .await
        .unwrap();

    assert!(status.lan_wt_active);
    assert_eq!(status.lan_wt_cert_hashes.len(), 1);

    let wt_addr = host.bound_lan_wt_addr().expect("WebTransport UDP bound");
    let pairing = host.start_pairing().await.unwrap();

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
    let url = format!("https://127.0.0.1:{}/v3", wt_addr.port());
    let web_key = DeviceKey::generate().unwrap();

    // 1. Pair over WebTransport using Noise IKpsk1 + RemoteDevicePlatform::Web.
    {
        let conn = wt_client.connect(&url).await.unwrap();

        let (mut send, mut recv) = conn.open_bi().await.unwrap().await.unwrap();

        let offer = Preface::pairing_offer().encode();

        wt_send_msg(&mut send, &offer).await;

        let answer_raw = wt_recv_msg(&mut recv).await;
        let answer = Preface::decode(&answer_raw).unwrap().encode();

        let prologue =
            build_noise_prologue(nmd_remote_core::PrefaceType::Pairing, &offer, &answer).unwrap();

        let mut hs = NoiseHandshake::initiator_ikpsk1(
            &web_key,
            &parsed.host_public_key,
            &parsed.psk,
            &prologue,
        )
        .unwrap();

        let client_hello = RemoteClientHello {
            device_name: "Chrome on Windows".to_string(),
            platform: RemoteDevicePlatform::Web,
            app_version: "3.0.0-web".to_string(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            hello_ms: 1000,
        };

        let msg1 = hs
            .write_message(&serde_json::to_vec(&client_hello).unwrap())
            .unwrap();

        wt_send_msg(&mut send, &msg1).await;

        let msg2 = wt_recv_msg(&mut recv).await;

        let host_hello: RemoteHostHello =
            serde_json::from_slice(&hs.read_message(&msg2).unwrap()).unwrap();

        assert_eq!(host_hello.host_id, parsed.host_id);
        assert_eq!(host_hello.lan_wt_cert_hashes, parsed.lan_wt_cert_hashes);
    }

    // 2. Open an authenticated channel over WebTransport using Noise IK and send Ping RPC.
    {
        let conn = wt_client.connect(&url).await.unwrap();

        let (mut send, mut recv) = conn.open_bi().await.unwrap().await.unwrap();

        let offer = Preface::channel_offer().encode();

        wt_send_msg(&mut send, &offer).await;

        let answer_raw = wt_recv_msg(&mut recv).await;
        let answer = Preface::decode(&answer_raw).unwrap().encode();

        let prologue =
            build_noise_prologue(nmd_remote_core::PrefaceType::Channel, &offer, &answer).unwrap();

        let mut hs =
            NoiseHandshake::initiator_ik(&web_key, &parsed.host_public_key, &prologue).unwrap();

        let client_hello = RemoteClientHello {
            device_name: "Chrome on Windows".to_string(),
            platform: RemoteDevicePlatform::Web,
            app_version: "3.0.0-web".to_string(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            hello_ms: 2000,
        };

        let msg1 = hs
            .write_message(&serde_json::to_vec(&client_hello).unwrap())
            .unwrap();

        wt_send_msg(&mut send, &msg1).await;

        let msg2 = wt_recv_msg(&mut recv).await;

        let _host_hello: RemoteHostHello =
            serde_json::from_slice(&hs.read_message(&msg2).unwrap()).unwrap();

        let mut transport = hs.into_transport().unwrap();
        let mut reassembler = FrameReassembler::new();

        // First inbound message is HostReady event.
        let ready_ct = wt_recv_msg(&mut recv).await;
        let ready_pt = transport.decrypt(&ready_ct).unwrap();

        let (_, _, ready_payload) = reassembler
            .push_at_ms(decode_frame(&ready_pt).unwrap(), 100)
            .unwrap()
            .unwrap();

        let ready_msg: RemoteControlMessage = serde_json::from_slice(&ready_payload).unwrap();

        assert!(matches!(
            ready_msg,
            RemoteControlMessage::Event { event } if matches!(*event, RemoteEvent::HostReady { .. })
        ));

        // Verify host status reports Web platform and 1 active connection.
        let live_status = host.status().await;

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

        for frame in encode_frames(
            0,
            FrameType::ControlJson,
            &serde_json::to_vec(&ping_req).unwrap(),
        )
        .unwrap()
        {
            let ct = transport.encrypt(&frame).unwrap();

            wt_send_msg(&mut send, &ct).await;
        }

        let resp_ct = wt_recv_msg(&mut recv).await;
        let resp_pt = transport.decrypt(&resp_ct).unwrap();

        let (_, _, resp_payload) = reassembler
            .push_at_ms(decode_frame(&resp_pt).unwrap(), 200)
            .unwrap()
            .unwrap();

        let resp_msg: RemoteControlMessage = serde_json::from_slice(&resp_payload).unwrap();

        assert!(matches!(
            resp_msg,
            RemoteControlMessage::Response {
                id,
                result: RemoteResponseResult::Ok { .. }
            } if id == "wt-1"
        ));
    }

    host.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconcile_transports_preserves_and_cleanly_rebinds_configured_lan_port() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).unwrap());
    let html_renders = Arc::new(HtmlRenderStore::open(dir.path().join("html")).unwrap());

    let runtime = ChatRuntime::start(ChatRuntimeConfig::new(
        db,
        Arc::clone(&blobs),
        Arc::clone(&html_renders),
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

    let port_a = {
        let sock = TcpListener::bind("127.0.0.1:0").unwrap();

        sock.local_addr().unwrap().port()
    };

    let port_b = {
        let sock = TcpListener::bind("127.0.0.1:0").unwrap();

        sock.local_addr().unwrap().port()
    };

    let status = host
        .update_config(RemoteHostConfigPatch {
            enabled: Some(true),
            device_name: Some("Rebind Mac".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(port_a),
            lan_announce: Some(false),
            ..RemoteHostConfigPatch::default()
        })
        .await
        .unwrap();

    assert_eq!(status.lan_port, port_a);
    assert_eq!(host.bound_lan_addr().map(|a| a.port()), Some(port_a));
    assert_eq!(host.bound_lan_wt_addr().map(|a| a.port()), Some(port_a));

    // Unrelated config updates must not tear down or shift the bound LAN TCP/UDP port.
    for i in 0..5 {
        let updated = host
            .update_config(RemoteHostConfigPatch {
                device_name: Some(format!("Rebind Mac {i}")),
                web_app_url: FieldPatch::Set(format!("https://example.test/{i}")),
                ..RemoteHostConfigPatch::default()
            })
            .await
            .unwrap();

        assert_eq!(updated.lan_port, port_a);
        assert_eq!(host.bound_lan_addr().map(|a| a.port()), Some(port_a));
        assert_eq!(host.bound_lan_wt_addr().map(|a| a.port()), Some(port_a));
    }

    // Rapidly toggling LAN off/on must cleanly await TCP & WebTransport teardown before rebinding.
    for _ in 0..5 {
        host.update_config(RemoteHostConfigPatch {
            lan_enabled: Some(false),
            ..RemoteHostConfigPatch::default()
        })
        .await
        .unwrap();

        assert_eq!(host.bound_lan_addr(), None);
        assert_eq!(host.bound_lan_wt_addr(), None);

        host.update_config(RemoteHostConfigPatch {
            lan_enabled: Some(true),
            ..RemoteHostConfigPatch::default()
        })
        .await
        .unwrap();

        assert_eq!(host.bound_lan_addr().map(|a| a.port()), Some(port_a));
        assert_eq!(host.bound_lan_wt_addr().map(|a| a.port()), Some(port_a));
    }

    // Switching ports and immediately switching back must rebind port_a cleanly.
    host.update_config(RemoteHostConfigPatch {
        lan_port: Some(port_b),
        ..RemoteHostConfigPatch::default()
    })
    .await
    .unwrap();

    assert_eq!(host.bound_lan_addr().map(|a| a.port()), Some(port_b));
    assert_eq!(host.bound_lan_wt_addr().map(|a| a.port()), Some(port_b));

    host.update_config(RemoteHostConfigPatch {
        lan_port: Some(port_a),
        ..RemoteHostConfigPatch::default()
    })
    .await
    .unwrap();

    assert_eq!(host.bound_lan_addr().map(|a| a.port()), Some(port_a));
    assert_eq!(host.bound_lan_wt_addr().map(|a| a.port()), Some(port_a));

    host.shutdown();
}

#[tokio::test]
async fn dual_relay_host_and_client_failover_when_primary_shuts_down() {
    use nmd_relay_server::auth::sha256_hex;
    use nmd_relay_server::{AccessKeysSource, RelayServer, RelayServerConfig};
    use nmd_remote_core::protocol::RemoteRelayStatus;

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
            })
            .await
            .unwrap()
        }
    };

    let primary_relay = start_relay().await;
    let fallback_relay = start_relay().await;
    let primary_url = format!("http://{}", primary_relay.local_addr());
    let fallback_url = format!("http://{}", fallback_relay.local_addr());

    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).unwrap());
    let html_renders = Arc::new(HtmlRenderStore::open(dir.path().join("html")).unwrap());

    let runtime = ChatRuntime::start(ChatRuntimeConfig::new(
        db,
        Arc::clone(&blobs),
        Arc::clone(&html_renders),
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

    host.update_config(RemoteHostConfigPatch {
        enabled: Some(true),
        device_name: Some("Dual Relay Host".to_string()),
        lan_enabled: Some(false),
        lan_announce: Some(false),
        relay_url: FieldPatch::Set(primary_url.clone()),
        relay_fallback_url: FieldPatch::Set(fallback_url.clone()),
        relay_access_key: FieldPatch::Set(ACCESS_KEY.to_string()),
        ..RemoteHostConfigPatch::default()
    })
    .await
    .unwrap();

    // Wait for both primary and fallback control sockets to connect.
    timeout(Duration::from_secs(5), async {
        loop {
            let st = host.status().await;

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

    let pairing = host.start_pairing().await.unwrap();

    assert!(pairing.pairing_uri.contains("&rf="));

    let client_secrets =
        ClientSecretStore::open_with_key(dir.path().join("mobile"), [0x77u8; 32]).unwrap();

    let client_store = Arc::new(PairedHostStore::open(client_secrets).unwrap());
    let client_key = client_store.load_or_create_device_key().unwrap();

    let identity = ClientIdentityMeta {
        device_name: "Dual Relay Client".to_string(),
        platform: RemoteDevicePlatform::Ios,
        app_version: "3.0.0".to_string(),
    };

    let paired_record = pair_with_uri(&client_key, &identity, &pairing.pairing_uri)
        .await
        .unwrap();

    assert_eq!(
        paired_record
            .relay
            .as_ref()
            .map(|r| r.all_urls())
            .unwrap_or_default(),
        vec![primary_url.as_str(), fallback_url.as_str()]
    );

    client_store.upsert(paired_record.clone()).unwrap();

    // Shut down primary relay BEFORE connecting persistent client -> client must seamlessly
    // fail over to the fallback relay and complete HostInfo RPC.
    primary_relay.shutdown().await;

    let (events_tx, mut events_rx) = broadcast::channel(64);

    let client = RemoteHostClient::spawn(
        paired_record.host_id.clone(),
        client_key,
        identity,
        Arc::clone(&client_store),
        NetworkPreference::RelayOnly,
        events_tx,
    );

    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(ClientHostEvent::StateChanged {
                state: HostConnectionState::Online { path },
                ..
            }) = events_rx.recv().await
            {
                assert_eq!(path, RemoteConnectionPath::Relay);

                break;
            }
        }
    })
    .await
    .expect("client failed over to fallback relay");

    let info_val = client.request(RemoteCommand::HostInfo).await.unwrap();
    let info: RemoteHostInfo = serde_json::from_value(info_val).unwrap();

    assert_eq!(info.host_name, "Dual Relay Host");

    drop(client);

    host.shutdown();
    fallback_relay.shutdown().await;
}

#[tokio::test]
async fn v3_queue_rpc_replay_covers_errors_reorder_fallback_and_edit_clear() {
    use nmd_remote::RemoteTransportError;
    use nmd_remote_core::protocol::RemoteErrorCode;

    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).unwrap());
    let html_renders = Arc::new(HtmlRenderStore::open(dir.path().join("html")).unwrap());

    let runtime = ChatRuntime::start(ChatRuntimeConfig::new(
        db,
        Arc::clone(&blobs),
        Arc::clone(&html_renders),
    ))
    .await
    .unwrap();

    let provider = runtime
        .ensure_default_providers()
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap();

    let workspace = WorkspaceConfig {
        id: WorkspaceId::from("ws-q-rpc"),
        name: "Queue RPC".to_string(),
        root_path: dir.path().to_string_lossy().into_owned(),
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

    runtime.upsert_workspace(&workspace, Some(0)).await.unwrap();

    let chat = runtime
        .create_local_chat(
            &workspace.id,
            &provider,
            workspace.root_path.clone(),
            Some("Queue V3 Chat".to_string()),
        )
        .await
        .unwrap();

    let port = {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();

        listener.local_addr().unwrap().port()
    };

    let host = RemoteHostService::start_with_options(
        Arc::clone(&runtime),
        "3.0.0-test".to_string(),
        Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        false,
    )
    .await
    .unwrap();

    host.update_config(RemoteHostConfigPatch {
        enabled: Some(true),
        device_name: Some("Queue Host".to_string()),
        lan_enabled: Some(true),
        lan_port: Some(port),
        lan_announce: Some(false),
        ..RemoteHostConfigPatch::default()
    })
    .await
    .unwrap();

    let pairing = host.start_pairing().await.unwrap();

    let client_secrets =
        ClientSecretStore::open_with_key(dir.path().join("mobile"), [0x77u8; 32]).unwrap();

    let client_store = Arc::new(PairedHostStore::open(client_secrets).unwrap());
    let client_key = client_store.load_or_create_device_key().unwrap();

    let identity = ClientIdentityMeta {
        device_name: "Queue Client".to_string(),
        platform: RemoteDevicePlatform::Ios,
        app_version: "3.0.0".to_string(),
    };

    let paired = pair_with_uri(&client_key, &identity, &pairing.pairing_uri)
        .await
        .unwrap();

    client_store.upsert(paired.clone()).unwrap();

    let (events_tx, mut events_rx) = broadcast::channel(64);

    let client = RemoteHostClient::spawn(
        paired.host_id.clone(),
        client_key,
        identity,
        Arc::clone(&client_store),
        NetworkPreference::Auto,
        events_tx,
    );

    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(ClientHostEvent::StateChanged {
                state: HostConnectionState::Online { .. },
                ..
            }) = events_rx.recv().await
            {
                break;
            }
        }
    })
    .await
    .expect("client online");

    // 1. Inactive chat: QueueUpdate / QueueReorder / QueueSetEditing(Some) / Pause / Resume / Clear / Remove / Steer
    //    must surface NotFound via chat_err, while QueueSetEditing(None) returns {"updated": true}.
    for cmd in [
        RemoteCommand::QueueUpdate {
            chat_id: chat.chat_id.clone(),
            item_id: "i1".into(),
            text: "hi".into(),
        },
        RemoteCommand::QueueReorder {
            chat_id: chat.chat_id.clone(),
            item_id: "i1".into(),
            target_index: 0,
        },
        RemoteCommand::QueueSetEditing {
            chat_id: chat.chat_id.clone(),
            item_id: Some("i1".into()),
        },
        RemoteCommand::QueueRemove {
            chat_id: chat.chat_id.clone(),
            item_id: "i1".into(),
        },
        RemoteCommand::QueuePause {
            chat_id: chat.chat_id.clone(),
        },
        RemoteCommand::QueueResume {
            chat_id: chat.chat_id.clone(),
        },
        RemoteCommand::QueueClear {
            chat_id: chat.chat_id.clone(),
        },
        RemoteCommand::QueueSteer {
            chat_id: chat.chat_id.clone(),
            item_id: "i1".into(),
        },
    ] {
        let err = client.request(cmd).await.expect_err("inactive chat error");

        assert!(matches!(
            err,
            RemoteTransportError::Rpc(ref rpc) if rpc.code == RemoteErrorCode::NotFound
        ));
    }

    let cleared_inactive = client
        .request(RemoteCommand::QueueSetEditing {
            chat_id: chat.chat_id.clone(),
            item_id: None,
        })
        .await
        .expect("QueueSetEditing(None) returns updated:true");

    assert_eq!(cleared_inactive, serde_json::json!({ "updated": true }));

    // 2. After ChatAttach, verify InvalidRequest on empty update, missing-item booleans,
    //    reorder fallback, pause/resume/clear ok, and steer error on hibernated chat.
    client
        .request(RemoteCommand::ChatAttach {
            chat_id: chat.chat_id.clone(),
            page_size: Some(20),
            since_revision: None,
        })
        .await
        .expect("attach");

    let empty_err = client
        .request(RemoteCommand::QueueUpdate {
            chat_id: chat.chat_id.clone(),
            item_id: "i1".into(),
            text: "   ".into(),
        })
        .await
        .expect_err("empty QueueUpdate must fail");

    assert!(matches!(
        empty_err,
        RemoteTransportError::Rpc(ref rpc) if rpc.code == RemoteErrorCode::BadRequest
    ));

    assert_eq!(
        client
            .request(RemoteCommand::QueueUpdate {
                chat_id: chat.chat_id.clone(),
                item_id: "missing".into(),
                text: "valid".into(),
            })
            .await
            .unwrap(),
        serde_json::json!({ "updated": false })
    );

    assert_eq!(
        client
            .request(RemoteCommand::QueueReorder {
                chat_id: chat.chat_id.clone(),
                item_id: "missing".into(),
                target_index: 2,
            })
            .await
            .unwrap(),
        serde_json::json!({ "moved": false })
    );

    assert_eq!(
        client
            .request(RemoteCommand::QueueSetEditing {
                chat_id: chat.chat_id.clone(),
                item_id: Some("missing".into()),
            })
            .await
            .unwrap(),
        serde_json::json!({ "updated": false })
    );

    assert_eq!(
        client
            .request(RemoteCommand::QueueSetEditing {
                chat_id: chat.chat_id.clone(),
                item_id: None,
            })
            .await
            .unwrap(),
        serde_json::json!({ "updated": true })
    );

    assert_eq!(
        client
            .request(RemoteCommand::QueueRemove {
                chat_id: chat.chat_id.clone(),
                item_id: "missing".into(),
            })
            .await
            .unwrap(),
        serde_json::json!({ "removed": false })
    );

    assert_eq!(
        client
            .request(RemoteCommand::QueuePause {
                chat_id: chat.chat_id.clone(),
            })
            .await
            .unwrap(),
        serde_json::json!({ "ok": true })
    );

    assert_eq!(
        client
            .request(RemoteCommand::QueueResume {
                chat_id: chat.chat_id.clone(),
            })
            .await
            .unwrap(),
        serde_json::json!({ "ok": true })
    );

    assert_eq!(
        client
            .request(RemoteCommand::QueueClear {
                chat_id: chat.chat_id.clone(),
            })
            .await
            .unwrap(),
        serde_json::json!({ "ok": true })
    );

    assert!(
        client
            .request(RemoteCommand::QueueSteer {
                chat_id: chat.chat_id.clone(),
                item_id: "i1".into(),
            })
            .await
            .is_err()
    );

    client.shutdown();
    host.shutdown();
}
