use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use nmd_base::id::{ExternalChatId, ProviderId, WorkspaceId};
use nmd_chat::agent_client::{BoxFuture, ChatSessionStart, SharedAgentClient};
use nmd_chat::error::ChatError;
use nmd_chat::runtime::{ChatRuntime, ChatRuntimeConfig, CreateChatRequest};
use nmd_chat::test_support::{TestAgentClient, fn_client_factory};
use nmd_protocol::chat::{ChatConfigOption, ConfigSelectOption};
use nmd_protocol::provider::{ModelDiscoverySource, ModelOptionDescriptor};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::provider::{
    AcpProviderOptions, CodexProviderOptions, ProviderApiConfig, ProviderConfig, ProviderOptions,
};
use nmd_storage::records::WorkspaceConfig;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc::unbounded_channel;
use tokio::task::JoinHandle;

fn make_provider(id: &str, options: ProviderOptions) -> ProviderConfig {
    ProviderConfig {
        id: ProviderId::from(id),
        name: id.to_string(),
        icon: id.to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: false,
        options,
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 0,
    }
}

fn thought_choice_values(options: Option<&[ModelOptionDescriptor]>) -> Vec<String> {
    options
        .unwrap_or_default()
        .iter()
        .find_map(|desc| match desc {
            ModelOptionDescriptor::Select { id, choices, .. } if id == "thought_level" => {
                Some(choices.iter().map(|c| c.value.clone()).collect())
            }
            _ => None,
        })
        .unwrap_or_default()
}

async fn spawn_static_json_server(
    status_line: &'static str,
    body: Value,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let payload = body.to_string();

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };

            let payload = payload.clone();

            tokio::spawn(async move {
                let mut req_buf = [0u8; 4096];
                let _ = stream.read(&mut req_buf).await;
                let response = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (format!("http://{addr}"), handle)
}

#[tokio::test]
async fn runtime_refresh_uses_endpoint_falls_back_on_404_and_preserves_cache_across_live_sessions()
{
    struct MockDiscoveryClient;

    impl TestAgentClient for MockDiscoveryClient {
        fn start_chat(
            &self,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            Box::pin(async {
                Ok(ChatSessionStart {
                    external_chat_id: ExternalChatId::from("ext-cli-1"),
                    config_options: vec![
                        ChatConfigOption::select(
                            "model",
                            "Model",
                            "cli-model-a",
                            vec![
                                ConfigSelectOption::new("cli-model-a", "CLI Model A"),
                                ConfigSelectOption::new("cli-model-b", "CLI Model B"),
                            ],
                        ),
                        ChatConfigOption::select(
                            "thought_level",
                            "Effort",
                            "high",
                            vec![
                                ConfigSelectOption::new("low", "Low"),
                                ConfigSelectOption::new("high", "High"),
                            ],
                        ),
                    ],
                    commands: Vec::new(),
                })
            })
        }

        fn set_config_option(
            &self,
            _external_chat_id: ExternalChatId,
            config_id: String,
            value: String,
        ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
            Box::pin(async move {
                if config_id == "model" && value == "cli-model-b" {
                    return Ok(vec![ChatConfigOption::select(
                        "model",
                        "Model",
                        "cli-model-b",
                        vec![
                            ConfigSelectOption::new("cli-model-a", "CLI Model A"),
                            ConfigSelectOption::new("cli-model-b", "CLI Model B"),
                        ],
                    )]);
                }

                Ok(Vec::new())
            })
        }
    }

    let tmp = tempdir().expect("tempdir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(tmp.path().join("blobs")).expect("blobs"));
    let html = Arc::new(HtmlRenderStore::open(tmp.path().join("html")).expect("html"));

    let cli_spawns = Arc::new(AtomicUsize::new(0));
    let cli_spawns_ref = Arc::clone(&cli_spawns);

    let factory = fn_client_factory(move |_req| {
        cli_spawns_ref.fetch_add(1, Ordering::SeqCst);
        let (_tx, rx) = unbounded_channel();
        Ok((Arc::new(MockDiscoveryClient) as SharedAgentClient, rx))
    });

    let mut cfg = ChatRuntimeConfig::new(db, blobs, html);
    cfg.client_factory = Some(factory);
    let runtime = ChatRuntime::new(cfg);

    // 1. Custom endpoint returning 200 uses HTTP directly without spawning CLI.
    let (ok_url, ok_server) = spawn_static_json_server(
        "200 OK",
        json!({
            "data": [
                {
                    "id": "ep-model-1",
                    "displayName": "Endpoint Model 1",
                    "supportedReasoningEfforts": ["low", "high"]
                },
                {
                    "id": "ep-model-2",
                    "displayName": "Endpoint Model 2"
                }
            ]
        }),
    )
    .await;

    let provider_ok = make_provider(
        "codex-ep",
        ProviderOptions::Codex(CodexProviderOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(ok_url, "sk-ep")),
            ..Default::default()
        }),
    );

    runtime
        .upsert_provider(&provider_ok)
        .await
        .expect("save ok provider");

    let ok_outcome = runtime
        .refresh_provider_models(&provider_ok.id)
        .await
        .expect("refresh endpoint");

    ok_server.abort();
    assert_eq!(ok_outcome.source, ModelDiscoverySource::CustomEndpoint);
    assert_eq!(ok_outcome.endpoint_error, None);
    assert_eq!(cli_spawns.load(Ordering::SeqCst), 0);
    assert_eq!(ok_outcome.models.len(), 2);
    assert_eq!(ok_outcome.models[0].slug, "ep-model-1");
    assert_eq!(
        thought_choice_values(ok_outcome.models[0].options.as_deref()),
        vec!["low", "high"]
    );
    assert!(ok_outcome.models[1].options.is_none());

    // Live chat start on custom-endpoint provider must NOT overwrite endpoint-discovered cache.
    let ws_id = WorkspaceId::from("ws-1");

    runtime
        .upsert_workspace(
            &WorkspaceConfig {
                id: ws_id.clone(),
                name: "Test WS".to_string(),
                root_path: tmp.path().to_string_lossy().into_owned(),
                additional_dirs: Vec::new(),
                trust_policy: None,
                default_provider_id: Some(provider_ok.id.clone()),
                workspace_type: WorkspaceType::Standard,
                bot_id: None,
                temporary: false,
                pinned: false,
                created_at_ms: 0,
                updated_at_ms: 0,
            },
            None,
        )
        .await
        .expect("save workspace");

    let _chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id: ws_id,
            provider: provider_ok.clone(),
            cwd: tmp.path().to_string_lossy().into_owned(),
            title: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");

    let snap = runtime
        .probe_provider(&provider_ok.id)
        .await
        .expect("probe after chat");

    let cached_slugs: Vec<String> = snap
        .discovered_models
        .unwrap_or_default()
        .into_iter()
        .map(|m| m.slug)
        .collect();
    assert_eq!(cached_slugs, vec!["ep-model-1", "ep-model-2"]);

    // 2. Custom endpoint returning 404 falls back to CLI with warning and per-model probing.
    let (missing_url, missing_server) =
        spawn_static_json_server("404 Not Found", json!({ "error": "not found" })).await;

    let provider_404 = make_provider(
        "acp-404",
        ProviderOptions::Acp(AcpProviderOptions {
            preset: Some("custom".to_string()),
            command: "my-acp".to_string(),
            custom_api: Some(ProviderApiConfig::with_plaintext_key(missing_url, "sk-404")),
            ..Default::default()
        }),
    );

    runtime
        .upsert_provider(&provider_404)
        .await
        .expect("save 404 provider");

    let fallback_outcome = runtime
        .refresh_provider_models(&provider_404.id)
        .await
        .expect("refresh with fallback");

    missing_server.abort();

    assert_eq!(
        fallback_outcome.source,
        ModelDiscoverySource::HarnessCliFallback
    );
    assert_eq!(fallback_outcome.endpoint_error.as_deref(), Some("HTTP 404"));
    assert_eq!(fallback_outcome.models.len(), 2);
    assert_eq!(fallback_outcome.models[0].slug, "cli-model-a");
    assert_eq!(
        thought_choice_values(fallback_outcome.models[0].options.as_deref()),
        vec!["low", "high"]
    );
    assert_eq!(fallback_outcome.models[1].slug, "cli-model-b");
    assert!(
        fallback_outcome.models[1].options.is_none(),
        "per-model CLI discovery must not copy model A efforts onto model B"
    );
}
