//! Per-protocol HTTP fetchers and response parsers for custom endpoint model discovery.

use std::collections::HashSet;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};

use nmd_agent_core::json_serde::{
    default_on_error, lenient_bool, non_empty_trimmed, parse_map_ref, parse_value_ref,
};
use nmd_base::format::truncate_chars_ascii_ellipsis;
use nmd_protocol::provider::DiscoveredProviderModel;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde_json::{Map, Value};
use url::Url;

use crate::model_discovery::parsing::{
    RawModelEntry, build_cloud_code_models_url, build_versioned_models_urls, push_unique_model,
};
use crate::model_discovery::{EndpointAuth, EndpointModelFetchError, read_capped_json_body};

const ANTHROPIC_API_VERSION: &str = "2023-06-01";
const ANTHROPIC_PAGE_LIMIT: &str = "100";
const GEMINI_PAGE_SIZE: &str = "1000";
const MAX_DISCOVERY_PAGES: usize = 10;
const MAX_HTTP_ERROR_SNIPPET_CHARS: usize = 200;

async fn try_candidate_urls<F, Fut>(
    candidates: &[Url],
    missing_message: &str,
    mut fetch_url: F,
) -> Result<Vec<DiscoveredProviderModel>, EndpointModelFetchError>
where
    F: FnMut(Url) -> Fut,
    Fut: Future<Output = Result<Vec<DiscoveredProviderModel>, EndpointModelFetchError>>,
{
    let mut last_unsupported: Option<EndpointModelFetchError> = None;

    for (idx, candidate_url) in candidates.iter().enumerate() {
        match fetch_url(candidate_url.clone()).await {
            Ok(models) => return Ok(models),
            Err(err @ EndpointModelFetchError::Unsupported { status, .. }) => {
                last_unsupported = Some(err);
                if idx + 1 < candidates.len() && status == Some(StatusCode::NOT_FOUND.as_u16()) {
                    continue;
                }
                return Err(last_unsupported.unwrap());
            }
            Err(err) => return Err(err),
        }
    }

    Err(last_unsupported
        .unwrap_or_else(|| EndpointModelFetchError::unsupported(None, missing_message.to_string())))
}

async fn read_json_if_supported(
    response: reqwest::Response,
) -> Result<(StatusCode, Value), EndpointModelFetchError> {
    let status = response.status();

    if is_unsupported_status(status) {
        return Err(EndpointModelFetchError::unsupported(
            Some(status.as_u16()),
            format!("HTTP {}", status.as_u16()),
        ));
    }
    if !status.is_success() {
        return Err(error_for_http_status(status, response).await);
    }

    let payload = read_capped_json_body(response).await?;
    Ok((status, payload))
}

type ModelsPage = (Vec<DiscoveredProviderModel>, Option<String>);

type ModelsPageParser = fn(&Value) -> Option<ModelsPage>;

struct PaginatedFetchSpec<'a> {
    limit_param: &'a str,
    limit_value: &'a str,
    cursor_param: &'a str,
    unrecognized_message: &'a str,
    parse_page: ModelsPageParser,
}

async fn fetch_paginated_models<F, Fut>(
    base_models_url: &Url,
    spec: PaginatedFetchSpec<'_>,
    mut send_page: F,
) -> Result<Vec<DiscoveredProviderModel>, EndpointModelFetchError>
where
    F: FnMut(Url) -> Fut,
    Fut: Future<Output = Result<reqwest::Response, EndpointModelFetchError>>,
{
    let mut all_models = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor: Option<String> = None;

    for _page in 0..MAX_DISCOVERY_PAGES {
        let mut page_url = base_models_url.clone();

        {
            let mut query = page_url.query_pairs_mut();

            if !base_models_url
                .query_pairs()
                .any(|(key, _)| key == spec.limit_param)
            {
                query.append_pair(spec.limit_param, spec.limit_value);
            }

            if let Some(current) = cursor.as_deref() {
                query.append_pair(spec.cursor_param, current);
            }
        }

        let response = send_page(page_url).await?;
        let (status, payload) = read_json_if_supported(response).await?;

        let Some((page_models, next_cursor)) = (spec.parse_page)(&payload) else {
            return Err(EndpointModelFetchError::unsupported(
                Some(status.as_u16()),
                spec.unrecognized_message.to_string(),
            ));
        };

        for model in page_models {
            push_unique_model(&mut all_models, &mut seen, model);
        }

        match next_cursor {
            Some(next) if cursor.as_deref() != Some(next.as_str()) => {
                cursor = Some(next);
            }
            _ => break,
        }
    }

    Ok(all_models)
}

pub(crate) async fn fetch_openai_models(
    client: &Client,
    base_url: &Url,
    auth: &EndpointAuth,
) -> Result<Vec<DiscoveredProviderModel>, EndpointModelFetchError> {
    let candidates = build_versioned_models_urls(base_url, "v1");

    try_candidate_urls(
        &candidates,
        "Endpoint does not expose /models",
        |url| async move {
            let req = apply_bearer_auth(client.get(url).header(ACCEPT, "application/json"), auth)?;
            let response = req
                .send()
                .await
                .map_err(|err| EndpointModelFetchError::failed(format!("Request failed: {err}")))?;
            let (status, payload) = read_json_if_supported(response).await?;

            parse_openai_models_response(&payload).ok_or_else(|| {
                EndpointModelFetchError::unsupported(
                    Some(status.as_u16()),
                    "Response did not contain a recognized OpenAI model list".to_string(),
                )
            })
        },
    )
    .await
}

pub(crate) async fn fetch_anthropic_models(
    client: &Client,
    base_url: &Url,
    auth: &EndpointAuth,
) -> Result<Vec<DiscoveredProviderModel>, EndpointModelFetchError> {
    let candidates = build_versioned_models_urls(base_url, "v1");

    try_candidate_urls(
        &candidates,
        "Endpoint does not expose /v1/models",
        |candidate_url| async move {
            let use_bearer_override = AtomicBool::new(matches!(auth, EndpointAuth::Bearer(_)));
            let override_ref = &use_bearer_override;

            fetch_paginated_models(
                &candidate_url,
                PaginatedFetchSpec {
                    limit_param: "limit",
                    limit_value: ANTHROPIC_PAGE_LIMIT,
                    cursor_param: "after_id",
                    unrecognized_message:
                        "Response did not contain a recognized Anthropic model list",
                    parse_page: parse_anthropic_models_page,
                },
                |page_url| async move {
                    let initial_bearer = override_ref.load(Ordering::Relaxed);
                    let mut response =
                        send_anthropic_page(client, &page_url, auth, initial_bearer).await?;

                    if response.status() == StatusCode::UNAUTHORIZED
                        && !initial_bearer
                        && matches!(auth, EndpointAuth::AnthropicKeyWithBearerFallback(_))
                    {
                        override_ref.store(true, Ordering::Relaxed);
                        response = send_anthropic_page(client, &page_url, auth, true).await?;
                    }

                    Ok(response)
                },
            )
            .await
        },
    )
    .await
}

async fn send_anthropic_page(
    client: &Client,
    url: &Url,
    auth: &EndpointAuth,
    use_bearer: bool,
) -> Result<reqwest::Response, EndpointModelFetchError> {
    let mut req = client
        .get(url.clone())
        .header(ACCEPT, "application/json")
        .header(
            HeaderName::from_static("anthropic-version"),
            HeaderValue::from_static(ANTHROPIC_API_VERSION),
        );

    if use_bearer {
        req = apply_bearer_auth(req, auth)?;
    } else if let Some(secret) = auth.secret_value() {
        req = req.header(
            HeaderName::from_static("x-api-key"),
            parse_header_value(secret)?,
        );
    }

    req.send()
        .await
        .map_err(|err| EndpointModelFetchError::failed(format!("Request failed: {err}")))
}

pub(crate) async fn fetch_gemini_models(
    client: &Client,
    base_url: &Url,
    auth: &EndpointAuth,
) -> Result<Vec<DiscoveredProviderModel>, EndpointModelFetchError> {
    let candidates = build_versioned_models_urls(base_url, "v1beta");

    try_candidate_urls(
        &candidates,
        "Endpoint does not expose Gemini /models",
        |candidate_url| async move {
            fetch_paginated_models(
                &candidate_url,
                PaginatedFetchSpec {
                    limit_param: "pageSize",
                    limit_value: GEMINI_PAGE_SIZE,
                    cursor_param: "pageToken",
                    unrecognized_message: "Response did not contain a recognized Gemini model list",
                    parse_page: parse_gemini_models_page,
                },
                |page_url| async move {
                    let req = apply_gemini_auth(
                        client.get(page_url).header(ACCEPT, "application/json"),
                        auth,
                    )?;

                    req.send().await.map_err(|err| {
                        EndpointModelFetchError::failed(format!("Request failed: {err}"))
                    })
                },
            )
            .await
        },
    )
    .await
}

pub(crate) async fn fetch_cloud_code_models(
    client: &Client,
    base_url: &Url,
    auth: &EndpointAuth,
) -> Result<Vec<DiscoveredProviderModel>, EndpointModelFetchError> {
    let Some(secret) = auth.secret_value() else {
        return Err(EndpointModelFetchError::unsupported(
            None,
            "Cloud Code endpoint requires OAuth credentials".to_string(),
        ));
    };

    let url = build_cloud_code_models_url(base_url);
    let prefer_bearer = matches!(auth, EndpointAuth::Bearer(_)) || secret.starts_with("ya29.");
    let mut response = send_cloud_code_request(client, &url, secret, prefer_bearer).await?;

    if response.status() == StatusCode::UNAUTHORIZED && !prefer_bearer {
        response = send_cloud_code_request(client, &url, secret, true).await?;
    }

    let status = response.status();

    if is_unsupported_status(status)
        || status == StatusCode::UNAUTHORIZED
        || status == StatusCode::FORBIDDEN
    {
        return Err(EndpointModelFetchError::unsupported(
            Some(status.as_u16()),
            format!("Cloud Code HTTP {}", status.as_u16()),
        ));
    }
    if !status.is_success() {
        return Err(error_for_http_status(status, response).await);
    }

    let payload = read_capped_json_body(response).await?;

    parse_cloud_code_models_response(&payload).ok_or_else(|| {
        EndpointModelFetchError::unsupported(
            Some(status.as_u16()),
            "Response did not contain a recognized Cloud Code model map".to_string(),
        )
    })
}

async fn send_cloud_code_request(
    client: &Client,
    url: &Url,
    secret: &str,
    use_bearer: bool,
) -> Result<reqwest::Response, EndpointModelFetchError> {
    let mut req = client
        .post(url.clone())
        .header(ACCEPT, "application/json")
        .header(CONTENT_TYPE, "application/json")
        .body("{}");

    if use_bearer {
        req = req.header(
            AUTHORIZATION,
            parse_header_value(&format!("Bearer {secret}"))?,
        );
    } else {
        req = req.header(
            HeaderName::from_static("x-goog-api-key"),
            parse_header_value(secret)?,
        );
    }

    req.send()
        .await
        .map_err(|err| EndpointModelFetchError::failed(format!("Request failed: {err}")))
}

fn parse_header_value(raw: &str) -> Result<HeaderValue, EndpointModelFetchError> {
    HeaderValue::from_str(raw).map_err(|_| {
        EndpointModelFetchError::failed("API key contains invalid HTTP header characters")
    })
}

fn apply_bearer_auth(
    req: reqwest::RequestBuilder,
    auth: &EndpointAuth,
) -> Result<reqwest::RequestBuilder, EndpointModelFetchError> {
    let Some(secret) = auth.secret_value() else {
        return Ok(req);
    };

    Ok(req.header(
        AUTHORIZATION,
        parse_header_value(&format!("Bearer {secret}"))?,
    ))
}

fn apply_gemini_auth(
    req: reqwest::RequestBuilder,
    auth: &EndpointAuth,
) -> Result<reqwest::RequestBuilder, EndpointModelFetchError> {
    match auth {
        EndpointAuth::None => Ok(req),
        EndpointAuth::Bearer(token) => Ok(req.header(
            AUTHORIZATION,
            parse_header_value(&format!("Bearer {token}"))?,
        )),
        EndpointAuth::ApiKey(key) | EndpointAuth::AnthropicKeyWithBearerFallback(key) => Ok(req
            .header(
                HeaderName::from_static("x-goog-api-key"),
                parse_header_value(key)?,
            )),
    }
}

fn is_unsupported_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
    )
}

async fn error_for_http_status(
    status: StatusCode,
    response: reqwest::Response,
) -> EndpointModelFetchError {
    let body_hint = response
        .text()
        .await
        .ok()
        .and_then(|raw| extract_http_error_summary(&raw));

    let msg = match body_hint {
        Some(detail) => format!("HTTP {}: {detail}", status.as_u16()),
        None => format!("HTTP {}", status.as_u16()),
    };

    EndpointModelFetchError::failed(msg)
}

fn extract_http_error_summary(raw: &str) -> Option<String> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return None;
    }

    if let Ok(json) = serde_json::from_str::<Value>(trimmed) {
        let detail = json
            .get("error")
            .and_then(|err| {
                err.as_str()
                    .or_else(|| err.get("message").and_then(Value::as_str))
            })
            .or_else(|| json.get("message").and_then(Value::as_str))
            .map(str::trim)
            .filter(|val| !val.is_empty());

        if let Some(msg) = detail {
            return Some(truncate_chars_ascii_ellipsis(
                msg,
                MAX_HTTP_ERROR_SNIPPET_CHARS,
            ));
        }
    }

    let first_line = trimmed.lines().next().unwrap_or(trimmed).trim();
    (!first_line.is_empty())
        .then(|| truncate_chars_ascii_ellipsis(first_line, MAX_HTTP_ERROR_SNIPPET_CHARS))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ModelCollection {
    List(Vec<Value>),
    Map(Map<String, Value>),
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawModelsPage {
    #[serde(deserialize_with = "default_on_error")]
    data: Option<Vec<Value>>,
    #[serde(deserialize_with = "default_on_error")]
    models: Option<ModelCollection>,
    #[serde(deserialize_with = "lenient_bool")]
    has_more: bool,
    #[serde(deserialize_with = "non_empty_trimmed")]
    last_id: Option<String>,
    #[serde(rename = "nextPageToken", deserialize_with = "non_empty_trimmed")]
    next_page_token: Option<String>,
}

type ModelEntryParser = fn(&Map<String, Value>, Option<&str>) -> Option<DiscoveredProviderModel>;

fn trim_non_empty(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
}

fn collect_models_slice(
    entries: &[Value],
    parse_entry: ModelEntryParser,
) -> Vec<DiscoveredProviderModel> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();

    for entry in entries {
        if let Some(obj) = entry.as_object()
            && let Some(model) = parse_entry(obj, None)
        {
            push_unique_model(&mut models, &mut seen, model);
        }
    }

    models
}

fn collect_models(
    collection: ModelCollection,
    parse_entry: ModelEntryParser,
) -> Vec<DiscoveredProviderModel> {
    match collection {
        ModelCollection::List(entries) => collect_models_slice(&entries, parse_entry),
        ModelCollection::Map(map) => {
            let mut models = Vec::new();
            let mut seen = HashSet::new();

            for (key, entry) in &map {
                if let Some(obj) = entry.as_object()
                    && let Some(model) = parse_entry(obj, Some(key))
                {
                    push_unique_model(&mut models, &mut seen, model);
                }
            }

            models
        }
    }
}

/// Parses an OpenAI-compatible `/models` response (`{ data: [...] }`, bare array `[...]`,
/// or `{ models: [...] | { ... } }`), filtering out obvious non-chat models and extracting
/// only strict endpoint-provided thought-level metadata.
pub(crate) fn parse_openai_models_response(
    payload: &Value,
) -> Option<Vec<DiscoveredProviderModel>> {
    if let Some(entries) = payload.as_array() {
        return Some(collect_models_slice(entries, parse_openai_model_entry));
    }

    let page = parse_value_ref::<RawModelsPage>(payload)?;
    let collection = page.data.map(ModelCollection::List).or(page.models)?;
    Some(collect_models(collection, parse_openai_model_entry))
}

fn parse_openai_model_entry(
    obj: &Map<String, Value>,
    map_key: Option<&str>,
) -> Option<DiscoveredProviderModel> {
    let raw = parse_map_ref::<RawModelEntry>(obj)?;
    let slug = trim_non_empty(map_key)
        .or_else(|| raw.model.clone())
        .or_else(|| raw.id.clone())?;

    if raw.is_non_chat_openai(&slug) {
        return None;
    }

    let name = raw.display_name_or_name(&slug);
    Some(raw.into_discovered(slug, name, obj))
}

/// Parses one page of an Anthropic `/v1/models` response (`{ data: [...], has_more, last_id }`)
/// or a `{ models: ... }` proxy response.
pub(crate) fn parse_anthropic_models_page(
    payload: &Value,
) -> Option<(Vec<DiscoveredProviderModel>, Option<String>)> {
    let page = parse_value_ref::<RawModelsPage>(payload)?;
    let collection = page.data.map(ModelCollection::List).or(page.models)?;
    let models = collect_models(collection, parse_anthropic_model_entry);
    let next_cursor = page.has_more.then_some(page.last_id).flatten();
    Some((models, next_cursor))
}

fn parse_anthropic_model_entry(
    obj: &Map<String, Value>,
    map_key: Option<&str>,
) -> Option<DiscoveredProviderModel> {
    let raw = parse_map_ref::<RawModelEntry>(obj)?;
    let slug = trim_non_empty(map_key)
        .or_else(|| raw.id.clone())
        .or_else(|| raw.value.clone())?;
    let name = raw.display_name_or_name(&slug);
    Some(raw.into_discovered(slug, name, obj))
}

/// Parses one page of a Gemini `/v1beta/models` response (`{ models: [...], nextPageToken }`).
pub(crate) fn parse_gemini_models_page(
    payload: &Value,
) -> Option<(Vec<DiscoveredProviderModel>, Option<String>)> {
    let page = parse_value_ref::<RawModelsPage>(payload)?;
    let Some(ModelCollection::List(entries)) = page.models else {
        return None;
    };
    let models = collect_models_slice(&entries, parse_gemini_model_entry);
    Some((models, page.next_page_token))
}

fn parse_gemini_model_entry(
    obj: &Map<String, Value>,
    _map_key: Option<&str>,
) -> Option<DiscoveredProviderModel> {
    let raw = parse_map_ref::<RawModelEntry>(obj)?;

    if !raw.supports_gemini_generate_content() {
        return None;
    }

    let raw_name = raw.name.as_deref().or(raw.id.as_deref())?;

    let slug = raw_name
        .strip_prefix("models/")
        .unwrap_or(raw_name)
        .trim()
        .to_string();

    if slug.is_empty() {
        return None;
    }

    let name = raw.display_name.clone().unwrap_or_else(|| slug.clone());
    Some(raw.into_discovered(slug, name, obj))
}

/// Parses an Antigravity Cloud Code `v1internal:fetchAvailableModels` response.
pub(crate) fn parse_cloud_code_models_response(
    payload: &Value,
) -> Option<Vec<DiscoveredProviderModel>> {
    let page = parse_value_ref::<RawModelsPage>(payload)?;
    let collection = page.models?;
    Some(collect_models(collection, parse_cloud_code_entry))
}

fn parse_cloud_code_entry(
    obj: &Map<String, Value>,
    map_key: Option<&str>,
) -> Option<DiscoveredProviderModel> {
    let raw = parse_map_ref::<RawModelEntry>(obj)?;

    if raw.is_internal {
        return None;
    }

    let slug = trim_non_empty(map_key)
        .or_else(|| raw.model.clone())
        .or_else(|| raw.id.clone())
        .or_else(|| raw.name.clone())?;
    let name = raw.display_name_or_name(&slug);
    Some(raw.into_discovered(slug, name, obj))
}
