#![cfg(all(feature = "host", feature = "client"))]

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use nmd_protocol::id::WorkspaceId;
use nmd_protocol::remote::{
    RemoteCommand, RemoteConnectionPath, RemoteDevicePlatform, RemoteHostConfigPatch,
    RemoteHostInfo,
};
use nmd_protocol::workspace::WorkspaceConfig;
use nmd_remote::{
    ClientHostEvent, ClientIdentityMeta, ClientSecretStore, HostConnectionState, NetworkPreference,
    PairedHostStore, RemoteHostClient, RemoteHostService, pair_with_uri,
};
use nmd_runtime::app_runtime::{AppRuntime, AppRuntimeConfig};
use nmd_storage::blob_store::BlobStore;
use nmd_storage::database::SqliteDatabase;
use nmd_storage::html_render_store::HtmlRenderStore;
use parking_lot::Mutex;
use tempfile::tempdir;
use tokio::sync::broadcast;
use tokio::time::timeout;

#[tokio::test]
async fn end_to_end_v3_pairing_rpc_blobs_html_and_revocation() {
    let dir = tempdir().unwrap();
    let db = Arc::new(Mutex::new(SqliteDatabase::open_in_memory().unwrap()));
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).unwrap());
    let html_renders = Arc::new(HtmlRenderStore::open(dir.path().join("html")).unwrap());

    let runtime = AppRuntime::start(AppRuntimeConfig::new(
        Arc::clone(&db),
        Arc::clone(&blobs),
        Arc::clone(&html_renders),
    ))
    .await
    .unwrap();

    let providers = runtime.ensure_default_providers().unwrap();
    let provider = providers.first().cloned().unwrap();

    let workspace = WorkspaceConfig {
        id: WorkspaceId::from("ws-1"),
        name: "Demo Repo".to_string(),
        root_path: dir.path().to_string_lossy().into_owned(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: Some(provider.id.clone()),
        created_at_ms: 100,
        updated_at_ms: 100,
    };

    runtime.upsert_workspace(&workspace, Some(0)).unwrap();

    let chat = runtime
        .create_local_chat(
            &workspace.id,
            &provider,
            workspace.root_path.clone(),
            Some("Test Remote Chat".to_string()),
        )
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

    let pairing = host.start_pairing().unwrap();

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
    assert!(host.revoke_device(&client_key.device_id()).unwrap());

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
