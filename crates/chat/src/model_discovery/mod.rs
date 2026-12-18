//! Direct HTTP model and thought-level discovery against provider custom API endpoints.

mod parsing;
mod protocols;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::time::Duration;

use nmd_protocol::provider::{DiscoveredProviderModel, ProviderApiProtocol, ProviderKind};
use nmd_storage::provider::ProviderConfig;
use reqwest::{Client, NoProxy, Proxy};
use serde_json::Value;
use thiserror::Error;
use url::Url;

use self::parsing::normalize_http_base_url;
use self::protocols::{
    fetch_anthropic_models, fetch_cloud_code_models, fetch_gemini_models, fetch_openai_models,
};
use crate::provider_ops::{
    EffectiveProviderEnv, apply_resolved_env, get_env_value, provider_custom_api_env_names,
    provider_has_custom_endpoint, resolve_custom_endpoint_base_url, resolve_provider_api_protocol,
};

const ENDPOINT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const ENDPOINT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_ENDPOINT_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndpointAuth {
    None,
    ApiKey(String),
    Bearer(String),
    AnthropicKeyWithBearerFallback(String),
}

impl EndpointAuth {
    pub(crate) fn secret_value(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::ApiKey(val) | Self::Bearer(val) | Self::AnthropicKeyWithBearerFallback(val) => {
                let trimmed = val.trim();

                (!trimmed.is_empty()).then_some(trimmed)
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedEndpointTarget {
    pub protocol: ProviderApiProtocol,
    pub base_url: String,
    pub auth: EndpointAuth,
    pub proxy_env: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum EndpointModelFetchError {
    #[error("{message}")]
    Unsupported {
        status: Option<u16>,
        message: String,
    },
    #[error("{0}")]
    Failed(String),
}

impl EndpointModelFetchError {
    pub(crate) fn unsupported(status: Option<u16>, message: impl Into<String>) -> Self {
        Self::Unsupported {
            status,
            message: message.into(),
        }
    }

    pub(crate) fn failed(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }
}

/// Resolves whether a provider should discover models via direct HTTP against its custom
/// endpoint, along with the effective protocol, base URL, auth strategy, and proxy settings.
pub fn resolve_endpoint_target(
    provider: &ProviderConfig,
    effective_env: &EffectiveProviderEnv,
    custom_api_key: Option<&str>,
    base_shell_env: &BTreeMap<String, String>,
) -> Option<ResolvedEndpointTarget> {
    if !provider_has_custom_endpoint(provider) {
        return None;
    }

    let mut merged_env = base_shell_env.clone();

    apply_resolved_env(&mut merged_env, effective_env);

    // Cloud-routed Claude deployments (Bedrock / Vertex / Foundry) use provider-specific
    // auth and endpoints unless the user selected an explicit API protocol override.
    if provider.kind() == ProviderKind::Claude
        && provider.options.custom_api_protocol().is_none()
        && claude_cloud_backend_enabled(&merged_env)
    {
        return None;
    }

    let base_url = resolve_custom_endpoint_base_url(provider, &effective_env.overrides)?;
    let protocol = resolve_provider_api_protocol(&provider.options);
    let auth = resolve_endpoint_auth(provider, protocol, effective_env, custom_api_key);
    let proxy_env = collect_proxy_env(&merged_env);

    Some(ResolvedEndpointTarget {
        protocol,
        base_url,
        auth,
        proxy_env,
    })
}

/// Fetches models and strict capability metadata from the resolved custom endpoint.
pub async fn fetch_models_from_endpoint(
    target: &ResolvedEndpointTarget,
) -> Result<Vec<DiscoveredProviderModel>, EndpointModelFetchError> {
    let base_url =
        normalize_http_base_url(&target.base_url).map_err(EndpointModelFetchError::failed)?;

    let client = build_http_client(&base_url, &target.proxy_env)?;

    match target.protocol {
        ProviderApiProtocol::OpenAi => fetch_openai_models(&client, &base_url, &target.auth).await,
        ProviderApiProtocol::Anthropic => {
            fetch_anthropic_models(&client, &base_url, &target.auth).await
        }
        ProviderApiProtocol::Gemini => fetch_gemini_models(&client, &base_url, &target.auth).await,
        ProviderApiProtocol::CloudCode => {
            fetch_cloud_code_models(&client, &base_url, &target.auth).await
        }
    }
}

fn resolve_endpoint_auth(
    provider: &ProviderConfig,
    protocol: ProviderApiProtocol,
    effective_env: &EffectiveProviderEnv,
    custom_api_key: Option<&str>,
) -> EndpointAuth {
    let trimmed_custom_key = custom_api_key.map(str::trim).filter(|val| !val.is_empty());

    let driver_key_env = provider_custom_api_env_names(&provider.options).1;

    match protocol {
        ProviderApiProtocol::Anthropic => {
            if let Some(key) = trimmed_custom_key {
                return EndpointAuth::AnthropicKeyWithBearerFallback(key.to_string());
            }

            if let Some(key) = get_non_empty_env(&effective_env.overrides, "ANTHROPIC_API_KEY") {
                return EndpointAuth::AnthropicKeyWithBearerFallback(key);
            }

            if let Some(token) = get_non_empty_env(&effective_env.overrides, "ANTHROPIC_AUTH_TOKEN")
            {
                return EndpointAuth::Bearer(token);
            }

            if let Some(env_name) = driver_key_env
                && let Some(key) = get_non_empty_env(&effective_env.overrides, env_name)
            {
                return EndpointAuth::AnthropicKeyWithBearerFallback(key);
            }

            EndpointAuth::None
        }
        ProviderApiProtocol::OpenAi => {
            if let Some(key) = trimmed_custom_key {
                return EndpointAuth::Bearer(key.to_string());
            }

            for env_name in ["OPENAI_API_KEY", "CODEX_API_KEY", "DEEPSEEK_API_KEY"] {
                if let Some(key) = get_non_empty_env(&effective_env.overrides, env_name) {
                    return EndpointAuth::Bearer(key);
                }
            }

            if let Some(env_name) = driver_key_env
                && let Some(key) = get_non_empty_env(&effective_env.overrides, env_name)
            {
                return EndpointAuth::Bearer(key);
            }

            EndpointAuth::None
        }
        ProviderApiProtocol::Gemini => {
            if let Some(key) = trimmed_custom_key {
                return EndpointAuth::ApiKey(key.to_string());
            }

            for env_name in ["GEMINI_API_KEY", "GOOGLE_API_KEY"] {
                if let Some(key) = get_non_empty_env(&effective_env.overrides, env_name) {
                    return EndpointAuth::ApiKey(key);
                }
            }

            if let Some(env_name) = driver_key_env
                && let Some(key) = get_non_empty_env(&effective_env.overrides, env_name)
            {
                return EndpointAuth::ApiKey(key);
            }

            EndpointAuth::None
        }
        ProviderApiProtocol::CloudCode => {
            if let Some(key) = trimmed_custom_key {
                return EndpointAuth::ApiKey(key.to_string());
            }

            for env_name in ["GEMINI_API_KEY", "GOOGLE_API_KEY"] {
                if let Some(key) = get_non_empty_env(&effective_env.overrides, env_name) {
                    return EndpointAuth::ApiKey(key);
                }
            }

            if let Some(env_name) = driver_key_env
                && let Some(key) = get_non_empty_env(&effective_env.overrides, env_name)
            {
                return EndpointAuth::ApiKey(key);
            }

            EndpointAuth::None
        }
    }
}

fn claude_cloud_backend_enabled(env: &BTreeMap<String, String>) -> bool {
    [
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ]
    .into_iter()
    .any(|name| {
        get_env_value(env, name).is_some_and(|val| {
            let norm = val.trim().to_ascii_lowercase();

            matches!(norm.as_str(), "1" | "true" | "yes")
        })
    })
}

fn get_non_empty_env(env: &BTreeMap<String, String>, key: &str) -> Option<String> {
    get_env_value(env, key)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
}

fn collect_proxy_env(merged_env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();

    for key in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "NODE_TLS_REJECT_UNAUTHORIZED",
    ] {
        if let Some(val) = get_non_empty_env(merged_env, key) {
            out.entry(key.to_ascii_uppercase()).or_insert(val);
        }
    }

    out
}

fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(addr)) => addr.is_loopback(),
        Some(url::Host::Ipv6(addr)) => addr.is_loopback(),
        None => false,
    }
}

fn build_http_client(
    base_url: &Url,
    proxy_env: &BTreeMap<String, String>,
) -> Result<Client, EndpointModelFetchError> {
    let mut builder = Client::builder()
        .connect_timeout(ENDPOINT_CONNECT_TIMEOUT)
        .timeout(ENDPOINT_REQUEST_TIMEOUT)
        .user_agent("NiuMaDev/model-discovery");

    let has_explicit_proxy = proxy_env.contains_key("ALL_PROXY")
        || proxy_env.contains_key("HTTP_PROXY")
        || proxy_env.contains_key("HTTPS_PROXY");

    if is_loopback_url(base_url) && !has_explicit_proxy {
        builder = builder.no_proxy();
    }

    let no_proxy_str = proxy_env.get("NO_PROXY").map(String::as_str);

    if let Some(all_proxy) = proxy_env.get("ALL_PROXY")
        && let Ok(mut proxy) = Proxy::all(all_proxy)
    {
        if let Some(no_proxy) = no_proxy_str.and_then(NoProxy::from_string) {
            proxy = proxy.no_proxy(Some(no_proxy));
        }

        builder = builder.proxy(proxy);
    } else {
        if let Some(http_proxy) = proxy_env.get("HTTP_PROXY")
            && let Ok(mut proxy) = Proxy::http(http_proxy)
        {
            if let Some(no_proxy) = no_proxy_str.and_then(NoProxy::from_string) {
                proxy = proxy.no_proxy(Some(no_proxy));
            }

            builder = builder.proxy(proxy);
        }

        if let Some(https_proxy) = proxy_env.get("HTTPS_PROXY")
            && let Ok(mut proxy) = Proxy::https(https_proxy)
        {
            if let Some(no_proxy) = no_proxy_str.and_then(NoProxy::from_string) {
                proxy = proxy.no_proxy(Some(no_proxy));
            }

            builder = builder.proxy(proxy);
        }
    }

    if proxy_env
        .get("NODE_TLS_REJECT_UNAUTHORIZED")
        .is_some_and(|val| val.trim() == "0")
    {
        builder = builder.danger_accept_invalid_certs(true);
    }

    builder
        .build()
        .map_err(|err| EndpointModelFetchError::failed(format!("HTTP client error: {err}")))
}

pub(crate) async fn read_capped_json_body(
    mut response: reqwest::Response,
) -> Result<Value, EndpointModelFetchError> {
    let status = response.status();

    let mut buf = Vec::new();

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| EndpointModelFetchError::failed(format!("Failed to read response: {err}")))?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_ENDPOINT_RESPONSE_BYTES {
            return Err(EndpointModelFetchError::failed(format!(
                "Model list response exceeded {} bytes",
                MAX_ENDPOINT_RESPONSE_BYTES
            )));
        }

        buf.extend_from_slice(&chunk);
    }

    serde_json::from_slice::<Value>(&buf).map_err(|_| {
        EndpointModelFetchError::unsupported(
            Some(status.as_u16()),
            "Endpoint returned non-JSON response for model list".to_string(),
        )
    })
}

/// Normalizes a raw custom base URL for external consumers such as DSH Cordis patches.
pub(crate) fn validate_custom_endpoint_url(raw: &str) -> Option<Url> {
    normalize_http_base_url(raw).ok()
}
