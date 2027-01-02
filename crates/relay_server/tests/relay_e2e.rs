use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::{SinkExt, StreamExt};
use http::HeaderValue;
use nmd_relay_server::auth::sha256_hex;
use nmd_relay_server::{
    AccessKeysSource, CLOSE_HOST_OFFLINE, MAX_RELAY_FRAME_BYTES, RelayServer, RelayServerConfig,
    RelayWebTransportConfig, RelayWebTransportTls,
};
use serde_json::Value;
use tempfile::tempdir;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use wtransport::tls::Sha256Digest;
use wtransport::{ClientConfig, Endpoint, VarInt};

const TEST_HOST_ID: &str = "0123456789abcdef";
const TEST_ACCESS_KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const TEST_HOST_TOKEN: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

async fn start_test_server(
    bindings_path: Option<PathBuf>,
    accept_timeout: Duration,
) -> RelayServer {
    let access_keys = format!(
        r#"{{"alice":"{}"}}"#,
        sha256_hex(TEST_ACCESS_KEY.as_bytes())
    );

    RelayServer::bind(RelayServerConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        access_keys: AccessKeysSource::InlineJson(access_keys),
        ticket_secret: Some("unit-test-ticket-secret".to_string()),
        cors_origins: Some("https://nmd.f32.io".to_string()),
        trusted_proxies: RelayServerConfig::default_trusted_proxies(),
        bindings_path,
        accept_timeout,
        webtransport: None,
    })
    .await
    .expect("bind relay server")
}

#[tokio::test]
async fn health_cors_push_501_and_ticket_flow() {
    let server = start_test_server(None, Duration::from_secs(5)).await;
    let base = format!("http://{}", server.local_addr());
    let http = reqwest::Client::new();

    // 1. /health with allowed Origin
    let resp = http
        .get(format!("{base}/health"))
        .header("origin", "https://nmd.f32.io")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://nmd.f32.io")
    );

    let body: Value = serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["version"], 4);
    assert_eq!(body["capabilities"]["webpush"], false);
    assert_eq!(body["capabilities"]["apns"], false);
    assert_eq!(body["capabilities"]["standby"], true);
    assert_eq!(body["capabilities"]["piggyback"], true);
    assert_eq!(body["capabilities"]["webtransport"], false);

    // 2. OPTIONS preflight
    let preflight = http
        .request(reqwest::Method::OPTIONS, format!("{base}/v4/ticket"))
        .header("origin", "https://nmd.f32.io")
        .send()
        .await
        .unwrap();
    assert_eq!(preflight.status(), 204);
    assert_eq!(
        preflight
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://nmd.f32.io")
    );

    // 3. Push endpoints return 501 so clients auto-route push to CF Worker
    let vapid = http
        .get(format!("{base}/v4/webpush/vapid-key"))
        .header("origin", "https://nmd.f32.io")
        .send()
        .await
        .unwrap();
    assert_eq!(vapid.status(), 501);
    let apns = http.post(format!("{base}/v4/push")).send().await.unwrap();
    assert_eq!(apns.status(), 501);

    // 4. Ticket requires valid Bearer
    let unauth = http.post(format!("{base}/v4/ticket")).send().await.unwrap();
    assert_eq!(unauth.status(), 401);

    let ticket_resp = http
        .post(format!("{base}/v4/ticket"))
        .header("authorization", format!("Bearer {TEST_ACCESS_KEY}"))
        .header("origin", "https://nmd.f32.io")
        .send()
        .await
        .unwrap();
    assert_eq!(ticket_resp.status(), 200);
    let ticket_json: Value = serde_json::from_slice(&ticket_resp.bytes().await.unwrap()).unwrap();
    assert!(ticket_json["ticket"].as_str().unwrap().contains('.'));
    assert!(ticket_json["expiresAtMs"].as_u64().unwrap() > 0);
    server.shutdown().await;
}

#[tokio::test]
async fn full_relay_control_ticket_accept_and_bidirectional_bridge() {
    let dir = tempdir().unwrap();
    let bindings_file = dir.path().join("bindings.json");
    let server = start_test_server(Some(bindings_file.clone()), Duration::from_secs(5)).await;
    let http_base = format!("http://{}", server.local_addr());
    let ws_base = format!("ws://{}", server.local_addr());

    // 1. Connect host control socket
    let mut ctrl_req = format!("{ws_base}/v4/host/{TEST_HOST_ID}")
        .into_client_request()
        .unwrap();
    ctrl_req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {TEST_ACCESS_KEY}")).unwrap(),
    );
    ctrl_req
        .headers_mut()
        .insert("x-host-token", HeaderValue::from_static(TEST_HOST_TOKEN));
    let (mut ctrl_ws, _) = connect_async(ctrl_req).await.unwrap();
    assert!(bindings_file.exists(), "host binding should be persisted");

    // 2. Host control JSON ping -> pong
    ctrl_ws
        .send(Message::Text(r#"{"t":"ping"}"#.into()))
        .await
        .unwrap();

    let pong = timeout(Duration::from_secs(2), ctrl_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(pong, Message::Text(r#"{"t":"pong"}"#.into()));

    // 3. Another host with wrong token must get 403
    let mut hijack_req = format!("{ws_base}/v4/host/{TEST_HOST_ID}")
        .into_client_request()
        .unwrap();
    hijack_req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {TEST_ACCESS_KEY}")).unwrap(),
    );

    hijack_req.headers_mut().insert(
        "x-host-token",
        HeaderValue::from_static(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ),
    );

    let hijack_err = connect_async(hijack_req).await.unwrap_err();
    assert!(
        hijack_err.to_string().contains("403"),
        "expected 403 on wrong host token, got {hijack_err}"
    );

    // 4. Browser client mints ticket and connects with Sec-WebSocket-Protocol
    let http = reqwest::Client::new();

    let ticket_json: Value = serde_json::from_slice(
        &http
            .post(format!("{http_base}/v4/ticket"))
            .header("authorization", format!("Bearer {TEST_ACCESS_KEY}"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap(),
    )
    .unwrap();
    let ticket = ticket_json["ticket"].as_str().unwrap();

    let mut client_req = format!("{ws_base}/v4/client/{TEST_HOST_ID}")
        .into_client_request()
        .unwrap();
    client_req
        .headers_mut()
        .insert("origin", HeaderValue::from_static("https://nmd.f32.io"));
    client_req.headers_mut().insert(
        "sec-websocket-protocol",
        HeaderValue::from_str(&format!("nmd.v4, nmd-ticket.{ticket}")).unwrap(),
    );

    let (mut client_ws, client_resp) = connect_async(client_req).await.unwrap();

    assert_eq!(
        client_resp
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok()),
        Some("nmd.v4")
    );

    // 5. Host receives {"t":"conn","id":...}
    let conn_msg = timeout(Duration::from_secs(2), ctrl_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    let conn_json: Value = match conn_msg {
        Message::Text(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("expected conn text frame, got {other:?}"),
    };

    assert_eq!(conn_json["t"], "conn");
    let conn_id = conn_json["id"].as_str().unwrap().to_string();

    // 6. Host connects /accept/{connId}
    let mut accept_req = format!("{ws_base}/v4/host/{TEST_HOST_ID}/accept/{conn_id}")
        .into_client_request()
        .unwrap();
    accept_req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {TEST_ACCESS_KEY}")).unwrap(),
    );
    accept_req
        .headers_mut()
        .insert("x-host-token", HeaderValue::from_static(TEST_HOST_TOKEN));
    let (mut host_data_ws, _) = connect_async(accept_req).await.unwrap();

    // 7. Client receives {"t":"open","id":...}
    let open_msg = timeout(Duration::from_secs(2), client_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    let open_json: Value = match open_msg {
        Message::Text(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("expected open text frame, got {other:?}"),
    };

    assert_eq!(open_json["t"], "open");
    assert_eq!(open_json["id"], conn_id);

    // 8. Bidirectional binary relay
    client_ws
        .send(Message::Binary(vec![1, 2, 3, 4].into()))
        .await
        .unwrap();

    let got_host = timeout(Duration::from_secs(2), host_data_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(got_host, Message::Binary(vec![1, 2, 3, 4].into()));
    host_data_ws
        .send(Message::Binary(vec![9, 8, 7].into()))
        .await
        .unwrap();

    let got_client = timeout(Duration::from_secs(2), client_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(got_client, Message::Binary(vec![9, 8, 7].into()));

    // 9. Close code forwarding (4403 device revoked)
    host_data_ws
        .close(Some(CloseFrame {
            code: CloseCode::from(4403),
            reason: "device revoked".into(),
        }))
        .await
        .unwrap();

    let close_msg = timeout(Duration::from_secs(2), client_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    match close_msg {
        Message::Close(Some(frame)) => assert_eq!(u16::from(frame.code), 4403),
        other => panic!("expected Close(4403), got {other:?}"),
    }

    server.shutdown().await;
}

#[tokio::test]
async fn oversize_frame_closes_with_1009_and_accept_timeout_closes_with_4404() {
    let server = start_test_server(None, Duration::from_millis(150)).await;
    let ws_base = format!("ws://{}", server.local_addr());

    // Host control connects
    let mut ctrl_req = format!("{ws_base}/v4/host/{TEST_HOST_ID}")
        .into_client_request()
        .unwrap();
    ctrl_req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {TEST_ACCESS_KEY}")).unwrap(),
    );
    ctrl_req
        .headers_mut()
        .insert("x-host-token", HeaderValue::from_static(TEST_HOST_TOKEN));
    let (mut ctrl_ws, _) = connect_async(ctrl_req).await.unwrap();

    // 1. Client times out if host never calls /accept
    let mut client1_req = format!("{ws_base}/v4/client/{TEST_HOST_ID}")
        .into_client_request()
        .unwrap();
    client1_req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {TEST_ACCESS_KEY}")).unwrap(),
    );
    let (mut client1_ws, _) = connect_async(client1_req).await.unwrap();
    let _ = timeout(Duration::from_secs(2), ctrl_ws.next())
        .await
        .unwrap();

    let timeout_close = timeout(Duration::from_secs(2), client1_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    match timeout_close {
        Message::Close(Some(frame)) => assert_eq!(u16::from(frame.code), CLOSE_HOST_OFFLINE),
        other => panic!("expected timeout Close(4404), got {other:?}"),
    }

    // 2. Oversize frame (> 128 KiB) triggers Close(1009)
    let mut client2_req = format!("{ws_base}/v4/client/{TEST_HOST_ID}")
        .into_client_request()
        .unwrap();
    client2_req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {TEST_ACCESS_KEY}")).unwrap(),
    );
    let (mut client2_ws, _) = connect_async(client2_req).await.unwrap();

    let conn_msg = timeout(Duration::from_secs(2), ctrl_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    let conn_id = match conn_msg {
        Message::Text(text) => serde_json::from_str::<Value>(&text).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string(),
        other => panic!("expected conn frame, got {other:?}"),
    };

    let mut accept_req = format!("{ws_base}/v4/host/{TEST_HOST_ID}/accept/{conn_id}")
        .into_client_request()
        .unwrap();
    accept_req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {TEST_ACCESS_KEY}")).unwrap(),
    );
    accept_req
        .headers_mut()
        .insert("x-host-token", HeaderValue::from_static(TEST_HOST_TOKEN));

    let (_host_ws, _) = connect_async(accept_req).await.unwrap();
    let _open = timeout(Duration::from_secs(2), client2_ws.next())
        .await
        .unwrap();

    client2_ws
        .send(Message::Binary(
            vec![0xAB; MAX_RELAY_FRAME_BYTES + 1].into(),
        ))
        .await
        .unwrap();

    let oversize_close = timeout(Duration::from_secs(2), client2_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    match oversize_close {
        Message::Close(Some(frame)) => assert_eq!(u16::from(frame.code), 1009),
        other => panic!("expected Close(1009), got {other:?}"),
    }

    server.shutdown().await;
}

#[tokio::test]
async fn v4_hosts_lists_owner_online_hosts_and_tracks_disconnects() {
    const BOB_ACCESS_KEY: &str = "11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff";
    const ALICE_HOST_2: &str = "1111222233334444";
    const BOB_HOST: &str = "9999888877776666";

    let access_keys = format!(
        r#"{{"alice":"{}","bob":"{}"}}"#,
        sha256_hex(TEST_ACCESS_KEY.as_bytes()),
        sha256_hex(BOB_ACCESS_KEY.as_bytes()),
    );

    let server = RelayServer::bind(RelayServerConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        access_keys: AccessKeysSource::InlineJson(access_keys),
        ticket_secret: Some("unit-test-ticket-secret".to_string()),
        cors_origins: Some("https://nmd.f32.io".to_string()),
        trusted_proxies: RelayServerConfig::default_trusted_proxies(),
        bindings_path: None,
        accept_timeout: Duration::from_secs(5),
        webtransport: None,
    })
    .await
    .expect("bind relay server");

    let http_base = format!("http://{}", server.local_addr());
    let ws_base = format!("ws://{}", server.local_addr());
    let http = reqwest::Client::new();

    // Unauthenticated request returns 401.
    let unauth = http
        .get(format!("{http_base}/v4/hosts"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);

    // Connect two hosts for alice and one host for bob.
    let connect_host = |host_id: &str,
                        access_key: &str,
                        host_token: &str,
                        host_name: Option<&str>,
                        platform: Option<&str>| {
        let mut req = format!("{ws_base}/v4/host/{host_id}")
            .into_client_request()
            .unwrap();
        req.headers_mut().insert(
            "authorization",
            HeaderValue::from_str(&format!("Bearer {access_key}")).unwrap(),
        );
        req.headers_mut()
            .insert("x-host-token", HeaderValue::from_str(host_token).unwrap());

        if let Some(name) = host_name {
            let encoded = URL_SAFE_NO_PAD.encode(name.as_bytes());
            req.headers_mut()
                .insert("x-host-name", HeaderValue::from_str(&encoded).unwrap());
        }

        if let Some(platform) = platform {
            req.headers_mut()
                .insert("x-host-platform", HeaderValue::from_str(platform).unwrap());
        }

        connect_async(req)
    };

    let (mut alice_ws_1, _) = connect_host(
        TEST_HOST_ID,
        TEST_ACCESS_KEY,
        TEST_HOST_TOKEN,
        Some("Alice MacBook Pro"),
        Some("macos"),
    )
    .await
    .unwrap();

    let (mut alice_ws_2, _) = connect_host(
        ALICE_HOST_2,
        TEST_ACCESS_KEY,
        "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
        Some("工作室主机"),
        Some("windows"),
    )
    .await
    .unwrap();

    let (mut bob_ws, _) = connect_host(
        BOB_HOST,
        BOB_ACCESS_KEY,
        "abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890",
        Some("Bob Linux"),
        Some("linux"),
    )
    .await
    .unwrap();

    // Alice only sees her own two hosts, never Bob's host.
    let resp = http
        .get(format!("{http_base}/v4/hosts"))
        .header("authorization", format!("Bearer {TEST_ACCESS_KEY}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();

    let alice_hosts: Vec<(&str, Option<&str>, Option<&str>)> = body["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            assert!(entry["connectedAtMs"].as_u64().unwrap() > 0);
            (
                entry["hostId"].as_str().unwrap(),
                entry["name"].as_str(),
                entry["platform"].as_str(),
            )
        })
        .collect();

    assert_eq!(
        alice_hosts,
        vec![
            (TEST_HOST_ID, Some("Alice MacBook Pro"), Some("macos")),
            (ALICE_HOST_2, Some("工作室主机"), Some("windows")),
        ]
    );

    // Disconnect one of Alice's hosts and confirm it drops from /v4/hosts.
    let _ = alice_ws_1.close(None).await;
    drop(alice_ws_1);

    timeout(Duration::from_secs(2), async {
        loop {
            let resp = http
                .get(format!("{http_base}/v4/hosts"))
                .header("authorization", format!("Bearer {TEST_ACCESS_KEY}"))
                .send()
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();

            let ids: Vec<String> = body["hosts"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|e| e["hostId"].as_str().map(ToString::to_string))
                .collect();

            if ids == vec![ALICE_HOST_2.to_string()] {
                break;
            }

            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("disconnected host should disappear from /v4/hosts");

    let _ = alice_ws_2.close(None).await;
    let _ = bob_ws.close(None).await;
    server.shutdown().await;
}

#[tokio::test]
async fn warm_standby_pool_and_piggybacked_handshake_deliver_zero_rtt_host_handoff() {
    let server = start_test_server(None, Duration::from_secs(5)).await;
    let ws_base = format!("ws://{}", server.local_addr());

    // 1. Host opens control socket and pre-registers one warm standby socket.
    let mut ctrl_req = format!("{ws_base}/v4/host/{TEST_HOST_ID}")
        .into_client_request()
        .unwrap();
    ctrl_req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {TEST_ACCESS_KEY}")).unwrap(),
    );
    ctrl_req
        .headers_mut()
        .insert("x-host-token", HeaderValue::from_static(TEST_HOST_TOKEN));
    let (mut ctrl_ws, _) = connect_async(ctrl_req).await.unwrap();

    let mut standby_req = format!("{ws_base}/v4/host/{TEST_HOST_ID}/standby")
        .into_client_request()
        .unwrap();
    standby_req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {TEST_ACCESS_KEY}")).unwrap(),
    );
    standby_req
        .headers_mut()
        .insert("x-host-token", HeaderValue::from_static(TEST_HOST_TOKEN));
    let (mut standby_ws, _) = connect_async(standby_req).await.unwrap();

    // Standby keepalive ping/pong works while idle.
    standby_ws
        .send(Message::Text(r#"{"t":"ping"}"#.into()))
        .await
        .unwrap();

    let pong = timeout(Duration::from_secs(2), standby_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(pong, Message::Text(r#"{"t":"pong"}"#.into()));

    // 2. Client connects with piggybacked init packet in X-NMD-Handshake header.
    let piggyback_bytes = b"NMDR\x01\x04\x04fake-noise-msg1-payload";
    let mut client_req = format!("{ws_base}/v4/client/{TEST_HOST_ID}")
        .into_client_request()
        .unwrap();
    client_req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {TEST_ACCESS_KEY}")).unwrap(),
    );
    client_req.headers_mut().insert(
        "x-nmd-handshake",
        HeaderValue::from_str(&URL_SAFE_NO_PAD.encode(piggyback_bytes)).unwrap(),
    );

    let (mut client_ws, _) = connect_async(client_req).await.unwrap();

    // 3. Standby socket receives the piggybacked binary frame immediately without /accept.
    let got_init = timeout(Duration::from_secs(2), standby_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(got_init, Message::Binary(piggyback_bytes.to_vec().into()));

    // 4. Client receives open frame with hs=true so it skips resending init packet.
    let open_msg = timeout(Duration::from_secs(2), client_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    let open_json: Value = match open_msg {
        Message::Text(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("expected open frame, got {other:?}"),
    };

    assert_eq!(open_json["t"], "open");
    assert_eq!(open_json["hs"], true);

    // 5. Control socket receives replenish signal instead of conn.
    let replenish_msg = timeout(Duration::from_secs(2), ctrl_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    let replenish_json: Value = match replenish_msg {
        Message::Text(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("expected replenish frame, got {other:?}"),
    };

    assert_eq!(replenish_json["t"], "replenish");

    // 6. Host replies with msg2 directly over the bridged standby socket.
    standby_ws
        .send(Message::Binary(b"noise-msg2-reply".to_vec().into()))
        .await
        .unwrap();

    let got_msg2 = timeout(Duration::from_secs(2), client_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    assert_eq!(
        got_msg2,
        Message::Binary(b"noise-msg2-reply".to_vec().into())
    );

    server.shutdown().await;
}

#[tokio::test]
async fn webtransport_client_bridges_to_host_standby_over_quic() {
    let access_keys = format!(
        r#"{{"alice":"{}"}}"#,
        sha256_hex(TEST_ACCESS_KEY.as_bytes())
    );

    let server = RelayServer::bind(RelayServerConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        access_keys: AccessKeysSource::InlineJson(access_keys),
        ticket_secret: Some("unit-test-ticket-secret".to_string()),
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
    .expect("bind relay server with webtransport");

    let http_base = format!("http://{}", server.local_addr());
    let ws_base = format!("ws://{}", server.local_addr());
    let wt_addr = server.wt_local_addr().expect("wt addr");
    let cert_hash_b64 = server.wt_cert_sha256_b64url().expect("wt cert hash");

    // 1. /health advertises webtransport capability, port, and cert hash.
    let http = reqwest::Client::new();

    let health: Value = serde_json::from_slice(
        &http
            .get(format!("{http_base}/health"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap(),
    )
    .unwrap();

    assert_eq!(health["capabilities"]["webtransport"], true);
    assert_eq!(health["webtransportPort"], wt_addr.port());
    assert_eq!(health["wtCertHashes"][0], cert_hash_b64);

    // 2. Host connects control + standby socket.
    let mut ctrl_req = format!("{ws_base}/v4/host/{TEST_HOST_ID}")
        .into_client_request()
        .unwrap();
    ctrl_req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {TEST_ACCESS_KEY}")).unwrap(),
    );
    ctrl_req
        .headers_mut()
        .insert("x-host-token", HeaderValue::from_static(TEST_HOST_TOKEN));
    let (_ctrl_ws, _) = connect_async(ctrl_req).await.unwrap();

    let mut standby_req = format!("{ws_base}/v4/host/{TEST_HOST_ID}/standby")
        .into_client_request()
        .unwrap();
    standby_req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {TEST_ACCESS_KEY}")).unwrap(),
    );
    standby_req
        .headers_mut()
        .insert("x-host-token", HeaderValue::from_static(TEST_HOST_TOKEN));
    let (mut standby_ws, _) = connect_async(standby_req).await.unwrap();

    // Ensure standby registration completes before dialing WebTransport.
    standby_ws
        .send(Message::Text(r#"{"t":"ping"}"#.into()))
        .await
        .unwrap();
    let _ = timeout(Duration::from_secs(2), standby_ws.next())
        .await
        .unwrap();

    // 3. Mint ticket and connect WebTransport client over QUIC.
    let ticket_json: Value = serde_json::from_slice(
        &http
            .post(format!("{http_base}/v4/ticket"))
            .header("authorization", format!("Bearer {TEST_ACCESS_KEY}"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap(),
    )
    .unwrap();
    let ticket = ticket_json["ticket"].as_str().unwrap();

    let hash_bytes: [u8; 32] = URL_SAFE_NO_PAD
        .decode(cert_hash_b64)
        .unwrap()
        .try_into()
        .unwrap();

    let wt_cfg = ClientConfig::builder()
        .with_bind_default()
        .with_server_certificate_hashes([Sha256Digest::new(hash_bytes)])
        .build();
    let endpoint = Endpoint::client(wt_cfg).unwrap();
    let wt_url = format!(
        "https://127.0.0.1:{}/v4/client/{TEST_HOST_ID}?ticket={ticket}",
        wt_addr.port()
    );
    let conn = endpoint.connect(&wt_url).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap().await.unwrap();

    // 4. Send 4-byte LE length-prefixed binary frame from WT client -> host standby WS.
    let payload = b"hello-over-quic-relay";
    send.write_all(&(payload.len() as u32).to_le_bytes())
        .await
        .unwrap();
    send.write_all(payload).await.unwrap();

    let got_host = timeout(Duration::from_secs(2), standby_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(got_host, Message::Binary(payload.to_vec().into()));

    // 5. Host standby WS -> WT client.
    let reply = b"reply-from-host";
    standby_ws
        .send(Message::Binary(reply.to_vec().into()))
        .await
        .unwrap();

    let mut len_buf = [0u8; 4];
    timeout(Duration::from_secs(2), recv.read_exact(&mut len_buf))
        .await
        .unwrap()
        .unwrap();
    let reply_len = u32::from_le_bytes(len_buf) as usize;
    let mut got_reply = vec![0u8; reply_len];
    recv.read_exact(&mut got_reply).await.unwrap();
    assert_eq!(got_reply, reply);

    conn.close(VarInt::from_u32(1000), b"done");
    server.shutdown().await;
}
