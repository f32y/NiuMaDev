use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use nmd_base::id::ProviderId;
use nmd_protocol::provider::{ModelOptionDescriptor, ProviderApiProtocol};
use nmd_storage::provider::{
    AcpProviderOptions, AntigravityProviderOptions, ClaudeProviderOptions, CodexProviderOptions,
    DshProviderOptions, ProviderApiConfig, ProviderConfig, ProviderEnvVar, ProviderOptions,
};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::parsing::{
    build_anthropic_models_urls, build_gemini_models_urls, build_openai_models_urls,
    extract_strict_thought_options, normalize_http_base_url,
};
use super::protocols::{
    parse_anthropic_models_page, parse_cloud_code_models_response, parse_gemini_models_page,
    parse_openai_models_response,
};
use super::*;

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

async fn spawn_mock_http_server<F>(handler: F) -> (String, JoinHandle<()>)
where
    F: Fn(Request<Incoming>) -> Response<Full<Bytes>> + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let handler = Arc::new(handler);

    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };

            let handler = Arc::clone(&handler);

            tokio::spawn(async move {
                let io = TokioIo::new(stream);

                let _ = http1::Builder::new()
                    .serve_connection(
                        io,
                        service_fn(move |req| {
                            let resp = handler(req);
                            async move { Ok::<_, Infallible>(resp) }
                        }),
                    )
                    .await;
            });
        }
    });

    (format!("http://{}", addr), task)
}

fn json_response(status: StatusCode, body: Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .expect("build response")
}

#[test]
fn url_builders_handle_root_versioned_and_models_paths() {
    let root = normalize_http_base_url("https://gateway.example").unwrap();
    let v1 = normalize_http_base_url("https://gateway.example/v1/").unwrap();
    let v4 = normalize_http_base_url("https://open.bigmodel.cn/api/paas/v4").unwrap();
    let exact = normalize_http_base_url("https://gateway.example/v1/models").unwrap();

    assert_eq!(
        build_openai_models_urls(&root)
            .into_iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>(),
        vec![
            "https://gateway.example/v1/models",
            "https://gateway.example/models",
        ]
    );

    assert_eq!(
        build_openai_models_urls(&v1)
            .into_iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>(),
        vec!["https://gateway.example/v1/models"]
    );

    assert_eq!(
        build_openai_models_urls(&v4)
            .into_iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>(),
        vec!["https://open.bigmodel.cn/api/paas/v4/models"]
    );

    assert_eq!(
        build_openai_models_urls(&exact)
            .into_iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>(),
        vec!["https://gateway.example/v1/models"]
    );

    assert_eq!(
        build_anthropic_models_urls(&root)
            .into_iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>(),
        vec![
            "https://gateway.example/v1/models",
            "https://gateway.example/models",
        ]
    );

    assert_eq!(
        build_gemini_models_urls(&root)
            .into_iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>(),
        vec![
            "https://gateway.example/v1beta/models",
            "https://gateway.example/models",
        ]
    );
}

#[test]
fn strict_thought_parser_never_fabricates_levels_from_booleans_or_names() {
    let boolean_only = json!({
        "id": "claude-opus-4-6",
        "capabilities": {
            "thinking": { "supported": true }
        }
    });
    assert!(extract_strict_thought_options(boolean_only.as_object().unwrap()).is_none());
    let param_hint_only = json!({
        "id": "openai/o3-pro",
        "supported_parameters": ["reasoning", "reasoning_effort"]
    });
    assert!(extract_strict_thought_options(param_hint_only.as_object().unwrap()).is_none());

    let anthropic_efforts = json!({
        "id": "claude-opus-4-6",
        "capabilities": {
            "effort": {
                "supported": true,
                "high": { "supported": true, "default": true },
                "low": { "supported": true },
                "max": { "supported": false },
                "medium": true
            }
        }
    });
    let parsed = extract_strict_thought_options(anthropic_efforts.as_object().unwrap())
        .expect("anthropic efforts");
    assert_eq!(
        thought_choice_values(Some(&parsed)),
        vec!["low", "medium", "high"]
    );

    let codex_efforts = json!({
        "id": "gpt-5-codex",
        "defaultReasoningEffort": "medium",
        "supportedReasoningEfforts": [
            { "reasoningEffort": "high", "description": "Deep reasoning" },
            { "reasoningEffort": "low" },
            { "reasoningEffort": "medium" }
        ]
    });
    let parsed_codex =
        extract_strict_thought_options(codex_efforts.as_object().unwrap()).expect("codex efforts");
    assert_eq!(
        thought_choice_values(Some(&parsed_codex)),
        vec!["low", "medium", "high"]
    );
}

#[test]
fn protocol_parsers_filter_non_chat_models_and_extract_metadata() {
    let openai_payload = json!({
        "data": [
            { "id": "text-embedding-3-large" },
            { "id": "whisper-1" },
            { "id": "dall-e-3" },
            {
                "id": "gpt-5.4",
                "displayName": "GPT-5.4",
                "supportedReasoningEfforts": ["low", "medium", "high"],
                "defaultReasoningEffort": "high",
                "isDefault": true
            },
            {
                "id": "deepseek-chat",
                "name": "DeepSeek Chat"
            }
        ]
    });
    let openai_models = parse_openai_models_response(&openai_payload).expect("openai models");

    assert_eq!(openai_models.len(), 2);
    assert_eq!(openai_models[0].slug, "gpt-5.4");
    assert_eq!(openai_models[0].name, "GPT-5.4");
    assert_eq!(openai_models[0].is_default, Some(true));
    assert_eq!(
        thought_choice_values(openai_models[0].options.as_deref()),
        vec!["low", "medium", "high"]
    );
    assert_eq!(openai_models[1].slug, "deepseek-chat");
    assert!(openai_models[1].options.is_none());

    let gemini_payload = json!({
        "models": [
            {
                "name": "models/embedding-001",
                "displayName": "Embedding 001",
                "supportedGenerationMethods": ["embedContent"]
            },
            {
                "name": "models/gemini-2.5-pro",
                "displayName": "Gemini 2.5 Pro",
                "description": "Reasoning model",
                "supportedGenerationMethods": ["generateContent", "countTokens"]
            }
        ],
        "nextPageToken": "page-2"
    });
    let (gemini_models, next_token) =
        parse_gemini_models_page(&gemini_payload).expect("gemini page");

    assert_eq!(gemini_models.len(), 1);
    assert_eq!(gemini_models[0].slug, "gemini-2.5-pro");
    assert_eq!(gemini_models[0].name, "Gemini 2.5 Pro");
    assert!(gemini_models[0].options.is_none());
    assert_eq!(next_token.as_deref(), Some("page-2"));

    let anthropic_payload = json!({
        "data": [
            {
                "id": "claude-sonnet-4-6",
                "display_name": "Claude Sonnet 4.6",
                "capabilities": {
                    "effort": { "low": true, "medium": true, "high": true }
                }
            }
        ],
        "has_more": true,
        "last_id": "claude-sonnet-4-6"
    });
    let (anthropic_models, cursor) =
        parse_anthropic_models_page(&anthropic_payload).expect("anthropic page");

    assert_eq!(anthropic_models.len(), 1);
    assert_eq!(
        thought_choice_values(anthropic_models[0].options.as_deref()),
        vec!["low", "medium", "high"]
    );
    assert_eq!(cursor.as_deref(), Some("claude-sonnet-4-6"));

    let cloud_code_payload = json!({
        "models": {
            "gemini-3-pro": {
                "displayName": "Gemini 3 Pro",
                "isRecommended": true,
                "supportedThinkingLevels": ["low", "high"]
            },
            "internal-eval": {
                "displayName": "Internal",
                "isInternal": true
            }
        }
    });
    let cc_models = parse_cloud_code_models_response(&cloud_code_payload).expect("cloud code");

    assert_eq!(cc_models.len(), 1);
    assert_eq!(cc_models[0].slug, "gemini-3-pro");
    assert_eq!(cc_models[0].is_default, Some(true));
    assert_eq!(
        thought_choice_values(cc_models[0].options.as_deref()),
        vec!["low", "high"]
    );
}

#[test]
fn resolve_endpoint_target_defaults_protocol_by_driver_and_honors_override() {
    let claude = make_provider(
        "claude-custom",
        ProviderOptions::Claude(ClaudeProviderOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://proxy.example",
                "sk-ant-1",
            )),
            ..Default::default()
        }),
    );

    let env = EffectiveProviderEnv::default();
    let shell = BTreeMap::new();
    let target =
        resolve_endpoint_target(&claude, &env, Some("sk-ant-1"), &shell).expect("claude target");
    assert_eq!(target.protocol, ProviderApiProtocol::Anthropic);
    assert_eq!(
        target.auth,
        EndpointAuth::AnthropicKeyWithBearerFallback("sk-ant-1".to_string())
    );
    let mut claude_bedrock = claude.clone();

    let mut bedrock_env = EffectiveProviderEnv::default();
    bedrock_env
        .overrides
        .insert("CLAUDE_CODE_USE_BEDROCK".to_string(), "1".to_string());
    assert!(
        resolve_endpoint_target(&claude_bedrock, &bedrock_env, Some("sk-ant-1"), &shell).is_none()
    );

    // An explicit protocol override bypasses the Bedrock auto-skip.
    claude_bedrock.options.set_custom_api(Some(
        ProviderApiConfig::with_plaintext_key("https://proxy.example", "sk-ant-1")
            .with_protocol(Some(ProviderApiProtocol::OpenAi)),
    ));
    let override_target =
        resolve_endpoint_target(&claude_bedrock, &bedrock_env, Some("sk-ant-1"), &shell)
            .expect("override target");
    assert_eq!(override_target.protocol, ProviderApiProtocol::OpenAi);
    assert_eq!(
        override_target.auth,
        EndpointAuth::Bearer("sk-ant-1".to_string())
    );

    let gemini_acp = make_provider(
        "gemini-acp",
        ProviderOptions::Acp(AcpProviderOptions {
            preset: Some("gemini-cli".to_string()),
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://gemini-proxy.example",
                "gm-key",
            )),
            ..Default::default()
        }),
    );
    let gemini_target =
        resolve_endpoint_target(&gemini_acp, &env, Some("gm-key"), &shell).expect("gemini target");
    assert_eq!(gemini_target.protocol, ProviderApiProtocol::Gemini);

    let agy = make_provider(
        "agy-custom",
        ProviderOptions::Antigravity(AntigravityProviderOptions {
            extra_args: vec![
                "--cloud_code_endpoint".to_string(),
                "https://cc.example".to_string(),
            ],
            ..Default::default()
        }),
    );
    let agy_target = resolve_endpoint_target(&agy, &env, None, &shell).expect("agy target");

    assert_eq!(agy_target.protocol, ProviderApiProtocol::CloudCode);
    assert_eq!(agy_target.base_url, "https://cc.example");

    let mut dsh = make_provider(
        "dsh-env",
        ProviderOptions::Dsh(DshProviderOptions::default()),
    );

    dsh.env.push(ProviderEnvVar {
        id: "e1".to_string(),
        name: "DEEPSEEK_BASE_URL".to_string(),
        value: "https://ds-proxy.example/v1".to_string(),
        enabled: true,
        sensitive: false,
        unset: None,
        redacted: None,
    });

    let mut dsh_env = EffectiveProviderEnv::default();
    dsh_env.overrides.insert(
        "DEEPSEEK_BASE_URL".to_string(),
        "https://ds-proxy.example/v1".to_string(),
    );
    dsh_env
        .overrides
        .insert("DEEPSEEK_API_KEY".to_string(), "sk-ds".to_string());
    let dsh_target = resolve_endpoint_target(&dsh, &dsh_env, None, &shell).expect("dsh target");
    assert_eq!(dsh_target.protocol, ProviderApiProtocol::OpenAi);
    assert_eq!(dsh_target.base_url, "https://ds-proxy.example/v1");
    assert_eq!(dsh_target.auth, EndpointAuth::Bearer("sk-ds".to_string()));

    let codex_no_endpoint = make_provider(
        "codex",
        ProviderOptions::Codex(CodexProviderOptions::default()),
    );
    assert!(resolve_endpoint_target(&codex_no_endpoint, &env, None, &shell).is_none());
}

#[tokio::test]
async fn anthropic_fetcher_paginates_and_retries_bearer_on_401() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);

    let (base_url, server_task) = spawn_mock_http_server(move |req| {
        calls_ref.fetch_add(1, Ordering::SeqCst);
        let uri = req.uri().to_string();

        let auth_hdr = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");

        if auth_hdr != "Bearer sk-proxy" {
            return json_response(StatusCode::UNAUTHORIZED, json!({ "error": "use bearer" }));
        }

        if uri.contains("after_id=m1") {
            json_response(
                StatusCode::OK,
                json!({
                    "data": [{ "id": "m2", "display_name": "Model 2" }],
                    "has_more": false
                }),
            )
        } else {
            json_response(
                StatusCode::OK,
                json!({
                    "data": [{
                        "id": "m1",
                        "display_name": "Model 1",
                        "capabilities": { "effort": { "low": true, "high": true } }
                    }],
                    "has_more": true,
                    "last_id": "m1"
                }),
            )
        }
    })
    .await;

    let target = ResolvedEndpointTarget {
        protocol: ProviderApiProtocol::Anthropic,
        base_url,
        auth: EndpointAuth::AnthropicKeyWithBearerFallback("sk-proxy".to_string()),
        proxy_env: BTreeMap::new(),
    };

    let models = fetch_models_from_endpoint(&target)
        .await
        .expect("anthropic models");

    server_task.abort();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].slug, "m1");
    assert_eq!(
        thought_choice_values(models[0].options.as_deref()),
        vec!["low", "high"]
    );
    assert_eq!(models[1].slug, "m2");
    assert!(models[1].options.is_none());
}

#[tokio::test]
async fn openai_fetcher_falls_back_from_v1_models_to_models_and_classifies_404_as_unsupported() {
    let (base_url, server_task) = spawn_mock_http_server(|req| {
        if req.uri().path() == "/models" {
            json_response(
                StatusCode::OK,
                json!({
                    "data": [{ "id": "custom-llm" }]
                }),
            )
        } else {
            json_response(StatusCode::NOT_FOUND, json!({ "error": "not found" }))
        }
    })
    .await;

    let target = ResolvedEndpointTarget {
        protocol: ProviderApiProtocol::OpenAi,
        base_url,
        auth: EndpointAuth::Bearer("sk-test".to_string()),
        proxy_env: BTreeMap::new(),
    };

    let models = fetch_models_from_endpoint(&target)
        .await
        .expect("fallback /models");
    server_task.abort();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].slug, "custom-llm");

    let (missing_url, missing_task) = spawn_mock_http_server(|_req| {
        json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": "no models endpoint" }),
        )
    })
    .await;

    let missing_target = ResolvedEndpointTarget {
        protocol: ProviderApiProtocol::OpenAi,
        base_url: missing_url,
        auth: EndpointAuth::None,
        proxy_env: BTreeMap::new(),
    };

    let err = fetch_models_from_endpoint(&missing_target)
        .await
        .expect_err("404 unsupported");
    missing_task.abort();

    assert!(matches!(
        err,
        EndpointModelFetchError::Unsupported {
            status: Some(404),
            ..
        }
    ));
}

#[tokio::test]
async fn gemini_fetcher_sends_header_key_and_paginates() {
    let (base_url, server_task) = spawn_mock_http_server(|req| {
        let key = req
            .headers()
            .get("x-goog-api-key")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");

        if key != "gm-secret" {
            return json_response(StatusCode::FORBIDDEN, json!({ "error": "bad key" }));
        }

        let uri = req.uri().to_string();

        if uri.contains("pageToken=next-1") {
            json_response(
                StatusCode::OK,
                json!({
                    "models": [{
                        "name": "models/gemini-2.5-flash",
                        "displayName": "Gemini 2.5 Flash",
                        "supportedGenerationMethods": ["generateContent"]
                    }]
                }),
            )
        } else {
            json_response(
                StatusCode::OK,
                json!({
                    "models": [{
                        "name": "models/gemini-2.5-pro",
                        "displayName": "Gemini 2.5 Pro",
                        "supportedGenerationMethods": ["generateContent"]
                    }],
                    "nextPageToken": "next-1"
                }),
            )
        }
    })
    .await;

    let target = ResolvedEndpointTarget {
        protocol: ProviderApiProtocol::Gemini,
        base_url,
        auth: EndpointAuth::ApiKey("gm-secret".to_string()),
        proxy_env: BTreeMap::new(),
    };

    let models = fetch_models_from_endpoint(&target)
        .await
        .expect("gemini models");
    server_task.abort();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].slug, "gemini-2.5-pro");
    assert_eq!(models[1].slug, "gemini-2.5-flash");
}
