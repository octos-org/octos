use std::path::{Component, Path};
use std::time::Duration;

use octos_ui_protocol::{
    LlmProviderCatalogItem, McpTransport, ProfileLlmTestParams, ProfileLlmTestResult, RpcError,
};
use serde_json::{Value, json};

use super::{map_store_err, map_team_err};
use crate::AppState;
use crate::auth::AuthIdentity;
use crate::mcp::{allow_private_urls, build_safe_http_client, validate_http_url_static};

pub(crate) fn resolve_scoped_profile_id<'a>(
    identity: &'a AuthIdentity,
    requested: Option<&'a str>,
) -> Result<&'a str, RpcError> {
    match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some(pid) if pid == identity.user.id || identity.is_admin() => Ok(pid),
        Some(_) => Err(RpcError::permission_denied(
            "cannot query another user's profile",
        )),
        None => Ok(&identity.user.id),
    }
}

pub(super) fn authorize_mcp_transport(
    state: &AppState,
    identity: &AuthIdentity,
    transport: &McpTransport,
) -> Result<(), RpcError> {
    match transport {
        McpTransport::Stdio { .. } => {
            if !state.config.solo_mode && !identity.is_admin() {
                return Err(RpcError::permission_denied(
                    "stdio MCP connectors require solo mode or admin authority",
                ));
            }
        }
        McpTransport::Http { url, .. } => {
            validate_http_url_static(url, allow_private_urls(state.config.solo_mode))
                .map_err(RpcError::permission_denied)?;
        }
    }
    Ok(())
}

pub(crate) fn resolve_non_admin_workspace_root(
    state: &AppState,
    identity: &AuthIdentity,
    requested: Option<&str>,
    create_personal_if_default: bool,
) -> Result<(String, Option<String>), RpcError> {
    let personal_dir = state
        .store
        .personal_workspace_dir(&identity.user.id)
        .map_err(map_store_err)?;
    let Some(req_raw) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        if create_personal_if_default {
            octos_store::ensure_private_dir(&personal_dir).map_err(map_store_err)?;
        }
        return Ok((personal_dir.to_string_lossy().to_string(), None));
    };

    let canon_req = std::fs::canonicalize(req_raw).map_err(|_| {
        RpcError::permission_denied("workspace_root is invalid or outside authorized workspaces")
    })?;
    if !canon_req.is_dir() {
        return Err(RpcError::permission_denied(
            "workspace_root must be an existing directory inside your authorized workspaces",
        ));
    }

    if create_personal_if_default && !personal_dir.exists() {
        let _ = octos_store::ensure_private_dir(&personal_dir);
    }
    if let Ok(canon_personal) = std::fs::canonicalize(&personal_dir)
        && canon_req.starts_with(&canon_personal)
    {
        return Ok((canon_req.to_string_lossy().to_string(), None));
    }

    let team_workspaces = state
        .store
        .list_team_workspaces_for_user(identity.team_actor())
        .map_err(map_team_err)?;
    for tws in team_workspaces {
        if let Ok(canon_tws) = std::fs::canonicalize(&tws.root)
            && canon_req.starts_with(&canon_tws)
        {
            return Ok((
                canon_req.to_string_lossy().to_string(),
                Some(tws.workspace_id),
            ));
        }
    }

    Err(RpcError::permission_denied(
        "workspace_root is outside your authorized workspaces",
    ))
}

pub(super) fn validate_team_workspace_custom_root(
    state: &AppState,
    raw_root: &str,
) -> Result<String, RpcError> {
    let candidate = Path::new(raw_root);
    if !candidate.is_absolute()
        || candidate
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(RpcError::permission_denied(
            "team workspace root must stay inside the server team workspaces directory",
        ));
    }
    let team_root = std::fs::canonicalize(state.store.team_workspaces_dir())
        .map_err(|e| RpcError::internal(format!("failed to resolve team workspaces root: {e}")))?;

    let mut suffix_parts = Vec::new();
    let mut cursor = candidate;
    while !cursor.exists() {
        let Some(name) = cursor.file_name() else {
            return Err(RpcError::permission_denied(
                "team workspace root must stay inside the server team workspaces directory",
            ));
        };
        suffix_parts.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            return Err(RpcError::permission_denied(
                "team workspace root must stay inside the server team workspaces directory",
            ));
        };
        cursor = parent;
    }

    let mut resolved = std::fs::canonicalize(cursor).map_err(|_| {
        RpcError::permission_denied(
            "team workspace root must stay inside the server team workspaces directory",
        )
    })?;
    for part in suffix_parts.into_iter().rev() {
        resolved.push(part);
    }
    if resolved == team_root || !resolved.starts_with(&team_root) {
        return Err(RpcError::permission_denied(
            "team workspace root must stay inside the server team workspaces directory",
        ));
    }
    Ok(resolved.to_string_lossy().to_string())
}

pub(super) fn urls_share_origin(a: &str, b: &str) -> bool {
    let Ok(ua) = url::Url::parse(a.trim()) else {
        return false;
    };
    let Ok(ub) = url::Url::parse(b.trim()) else {
        return false;
    };
    ua.scheme() == ub.scheme()
        && ua.host() == ub.host()
        && ua.port_or_known_default() == ub.port_or_known_default()
        && ua.username().is_empty()
        && ub.username().is_empty()
        && ua.password().is_none()
        && ub.password().is_none()
}

pub(super) fn urls_match_for_credential_reuse(a: &str, b: &str) -> bool {
    let Ok(ua) = url::Url::parse(a.trim()) else {
        return false;
    };
    let Ok(ub) = url::Url::parse(b.trim()) else {
        return false;
    };
    ua.scheme() == ub.scheme()
        && ua.host() == ub.host()
        && ua.port_or_known_default() == ub.port_or_known_default()
        && ua.path().trim_end_matches('/') == ub.path().trim_end_matches('/')
        && ua.username().is_empty()
        && ub.username().is_empty()
        && ua.password().is_none()
        && ub.password().is_none()
        && ua.query().is_none()
        && ub.query().is_none()
}

pub(super) fn llm_catalog() -> Vec<LlmProviderCatalogItem> {
    vec![
        LlmProviderCatalogItem {
            provider: "openai".into(),
            display_name: "OpenAI".into(),
            default_base_url: "https://api.openai.com/v1".into(),
            default_models: vec!["gpt-5".into(), "gpt-4.1".into(), "o4-mini".into()],
            supports_effort: true,
        },
        LlmProviderCatalogItem {
            provider: "openai-responses".into(),
            display_name: "OpenAI Responses".into(),
            default_base_url: "https://api.openai.com/v1".into(),
            default_models: vec!["gpt-5".into(), "gpt-4.1".into(), "o4-mini".into()],
            supports_effort: true,
        },
        LlmProviderCatalogItem {
            provider: "anthropic".into(),
            display_name: "Anthropic".into(),
            default_base_url: "https://api.anthropic.com/v1".into(),
            default_models: vec!["claude-sonnet-4-5".into(), "claude-opus-4-1".into()],
            supports_effort: true,
        },
        LlmProviderCatalogItem {
            provider: "gemini".into(),
            display_name: "Google Gemini".into(),
            default_base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
            default_models: vec!["gemini-2.5-pro".into(), "gemini-2.5-flash".into()],
            supports_effort: true,
        },
        LlmProviderCatalogItem {
            provider: "vertex".into(),
            display_name: "Google Vertex AI (Gemini)".into(),
            default_base_url: "https://aiplatform.googleapis.com".into(),
            default_models: vec!["gemini-2.5-pro".into(), "gemini-2.5-flash".into()],
            supports_effort: true,
        },
        LlmProviderCatalogItem {
            provider: "vertex-anthropic".into(),
            display_name: "Google Vertex AI (Claude)".into(),
            default_base_url: "https://aiplatform.googleapis.com".into(),
            default_models: vec![
                "claude-sonnet-4-5@20250929".into(),
                "claude-opus-4-6".into(),
            ],
            supports_effort: true,
        },
        LlmProviderCatalogItem {
            provider: "openai_compatible".into(),
            display_name: "OpenAI Compatible".into(),
            default_base_url: "http://127.0.0.1:8000/v1".into(),
            default_models: vec![],
            supports_effort: true,
        },
        LlmProviderCatalogItem {
            provider: "oasp".into(),
            display_name: "OASP".into(),
            default_base_url: "ws://127.0.0.1:8000/v1/oasp/ws".into(),
            default_models: vec![],
            supports_effort: true,
        },
    ]
}

pub(super) fn default_base_url_for_provider(provider: &str) -> &'static str {
    match provider.trim().to_ascii_lowercase().as_str() {
        "openai" | "openai-responses" | "openai_responses" | "responses" => {
            "https://api.openai.com/v1"
        }
        "anthropic" | "claude" => "https://api.anthropic.com/v1",
        "gemini" | "google" => "https://generativelanguage.googleapis.com/v1beta",
        "vertex" | "vertex-ai" | "vertex_ai" | "vertexai" | "vertex-gemini" | "vertex_gemini"
        | "vertex-anthropic" | "vertex_anthropic" | "vertex-claude" | "vertex_claude" => {
            "https://aiplatform.googleapis.com"
        }
        "oasp" => "ws://127.0.0.1:8000/v1/oasp/ws",
        "gaac" | "gaac-http" | "gaac_http" => "https://infer.gaac.cloud/v1",
        "gaac-oasp" | "gaac_oasp" => "wss://infer.gaac.cloud/v1/oasp/ws",
        "nodecode" => "https://api.nodecode.ai/v1",
        "hopscotch" => "https://api.hopscotchlabs.ai/v1",
        "martllm" => "https://api.martllm.com/v1",
        "trustedrouter" => "https://api.trustedrouter.com/v1",
        "scrokroad" => "https://api.scrokroad.com/v1",
        "aiapi-network" => "https://api.aiapi.network/v1",
        _ => "http://127.0.0.1:8000/v1",
    }
}

enum LlmProbeKind {
    OpenAi,
    Anthropic,
    Gemini,
    Vertex {
        protocol: octos_llm::Protocol,
        catalog_provider: &'static str,
    },
    Oasp,
}

fn classify_llm_probe(provider: &str) -> LlmProbeKind {
    match provider.trim().to_ascii_lowercase().as_str() {
        "anthropic" | "claude" => LlmProbeKind::Anthropic,
        "gemini" | "google" => LlmProbeKind::Gemini,
        "vertex" | "vertex-ai" | "vertex_ai" | "vertexai" | "vertex-gemini" | "vertex_gemini" => {
            LlmProbeKind::Vertex {
                protocol: octos_llm::Protocol::VertexGemini,
                catalog_provider: "vertex",
            }
        }
        "vertex-anthropic" | "vertex_anthropic" | "vertex-claude" | "vertex_claude" => {
            LlmProbeKind::Vertex {
                protocol: octos_llm::Protocol::VertexAnthropic,
                catalog_provider: "vertex-anthropic",
            }
        }
        "oasp" | "gaac-oasp" | "gaac_oasp" => LlmProbeKind::Oasp,
        _ => LlmProbeKind::OpenAi,
    }
}

fn strip_legacy_gemini_openai_suffix(trimmed: &str) -> &str {
    const LEGACY_V1BETA: &str = "/v1beta/openai";
    const LEGACY_V1: &str = "/v1/openai";
    if trimmed.len() >= LEGACY_V1BETA.len()
        && trimmed[trimmed.len() - LEGACY_V1BETA.len()..].eq_ignore_ascii_case(LEGACY_V1BETA)
    {
        return &trimmed[..trimmed.len() - "/openai".len()];
    }
    if trimmed.len() >= LEGACY_V1.len()
        && trimmed[trimmed.len() - LEGACY_V1.len()..].eq_ignore_ascii_case(LEGACY_V1)
    {
        return &trimmed[..trimmed.len() - "/openai".len()];
    }
    trimmed
}

fn is_official_vertex_url(base_url: &str) -> bool {
    url::Url::parse(base_url.trim()).is_ok_and(|url| {
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url
                .host_str()
                .is_some_and(octos_llm::vertex::is_vertex_host)
    })
}

pub(crate) fn parse_openai_models(body: &Value) -> Vec<String> {
    body["data"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn parse_gemini_models(body: &Value) -> Vec<String> {
    body["models"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    m.get("name")
                        .and_then(Value::as_str)
                        .map(|name| name.strip_prefix("models/").unwrap_or(name).to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn send_models_probe(
    req: reqwest::RequestBuilder,
    parse_models: fn(&Value) -> Vec<String>,
) -> ProfileLlmTestResult {
    match req.send().await {
        Ok(resp) => {
            let code = resp.status().as_u16();
            let ok = resp.status().is_success();
            let body: Value =
                crate::mcp::read_bounded_response_bytes(resp, crate::mcp::MAX_PROBE_RESPONSE_BYTES)
                    .await
                    .ok()
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                    .unwrap_or(json!({}));
            ProfileLlmTestResult {
                ok,
                status_code: Some(code),
                message: if ok {
                    None
                } else {
                    Some(format!("endpoint returned HTTP {code}"))
                },
                models: parse_models(&body),
            }
        }
        Err(err) => ProfileLlmTestResult {
            ok: false,
            status_code: None,
            message: Some(err.to_string()),
            models: Vec::new(),
        },
    }
}

fn test_vertex_llm_route(
    protocol: octos_llm::Protocol,
    catalog_provider: &str,
    base_url: &str,
    api_key: Option<&str>,
    allow_private: bool,
) -> Result<ProfileLlmTestResult, RpcError> {
    validate_http_url_static(base_url, allow_private).map_err(RpcError::permission_denied)?;
    let default_models = llm_catalog()
        .into_iter()
        .find(|item| item.provider == catalog_provider)
        .map(|item| item.default_models)
        .unwrap_or_default();
    let sample_model = default_models
        .first()
        .map(String::as_str)
        .unwrap_or("gemini-2.5-pro");

    let sa = if let Some(raw) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
        match octos_llm::vertex::ServiceAccount::from_json(raw) {
            Ok(sa) => sa,
            Err(err) => {
                return Ok(ProfileLlmTestResult {
                    ok: false,
                    status_code: None,
                    message: Some(err.to_string()),
                    models: Vec::new(),
                });
            }
        }
    } else if is_official_vertex_url(base_url) {
        let host_cred = std::env::var("VERTEX_SA_JSON")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("GOOGLE_APPLICATION_CREDENTIALS")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
        let Some(raw_env) = host_cred else {
            return Ok(ProfileLlmTestResult {
                ok: false,
                status_code: None,
                message: Some(
                    "Vertex AI requires service account JSON (VERTEX_SA_JSON or GOOGLE_APPLICATION_CREDENTIALS)"
                        .into(),
                ),
                models: Vec::new(),
            });
        };
        match octos_llm::vertex::ServiceAccount::from_json_or_path(&raw_env) {
            Ok(sa) => sa,
            Err(err) => {
                return Ok(ProfileLlmTestResult {
                    ok: false,
                    status_code: None,
                    message: Some(err.to_string()),
                    models: Vec::new(),
                });
            }
        }
    } else {
        return Ok(ProfileLlmTestResult {
            ok: false,
            status_code: None,
            message: Some(
                "Vertex AI requires service account JSON (VERTEX_SA_JSON or GOOGLE_APPLICATION_CREDENTIALS)"
                    .into(),
            ),
            models: Vec::new(),
        });
    };

    if let Err(err) =
        octos_llm::vertex::vertex_endpoint(protocol, base_url, &sa.project_id, sample_model)
    {
        return Ok(ProfileLlmTestResult {
            ok: false,
            status_code: None,
            message: Some(err.to_string()),
            models: Vec::new(),
        });
    }

    Ok(ProfileLlmTestResult {
        ok: true,
        status_code: None,
        message: None,
        models: default_models,
    })
}

pub(super) async fn test_or_fetch_llm_models(
    state: &AppState,
    identity: &AuthIdentity,
    p: ProfileLlmTestParams,
    allow_http_models_fallback: bool,
) -> Result<ProfileLlmTestResult, RpcError> {
    let requested_profile = p.profile_id.as_deref();
    let scoped_profile = resolve_scoped_profile_id(identity, requested_profile)?;
    let requested_provider = p
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let requested_base_url = p
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let saved = if let Some(id) = p.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let Some(route) = state.store.get_llm_route(id).map_err(map_store_err)? else {
            return Err(RpcError::not_found(format!("llm route not found: {id}")));
        };
        let allowed = route.config.profile_id == scoped_profile
            || (identity.is_admin()
                && requested_profile
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_none());
        if !allowed {
            return Err(RpcError::permission_denied(
                "cannot access another profile's LLM route",
            ));
        }
        Some(route)
    } else {
        let routes = state
            .store
            .list_llm_routes(scoped_profile)
            .map_err(map_store_err)?;
        match (requested_provider, requested_base_url) {
            (Some(req_prov), Some(req_url)) => routes.into_iter().find(|r| {
                r.config.provider.trim().eq_ignore_ascii_case(req_prov)
                    && urls_match_for_credential_reuse(req_url, &r.config.base_url)
            }),
            (Some(req_prov), None) => routes
                .into_iter()
                .find(|r| r.config.provider.trim().eq_ignore_ascii_case(req_prov)),
            (None, Some(req_url)) => routes
                .into_iter()
                .find(|r| urls_match_for_credential_reuse(req_url, &r.config.base_url)),
            (None, None) => routes.into_iter().next(),
        }
    };

    let saved_matches_provider = match (requested_provider, saved.as_ref()) {
        (Some(req_prov), Some(route)) => {
            route.config.provider.trim().eq_ignore_ascii_case(req_prov)
        }
        (None, Some(_)) => true,
        (_, None) => false,
    };

    let provider = requested_provider
        .map(ToOwned::to_owned)
        .or_else(|| saved.as_ref().map(|s| s.config.provider.clone()))
        .unwrap_or_else(|| "openai".to_string());

    // Never send a stored route's API key to a caller-overridden base_url or different provider.
    let saved_key_allowed = saved_matches_provider
        && match (requested_base_url, saved.as_ref()) {
            (None, Some(_)) => true,
            (Some(req_url), Some(route)) => {
                urls_match_for_credential_reuse(req_url, &route.config.base_url)
            }
            (_, None) => false,
        };

    let base_url = requested_base_url
        .map(ToOwned::to_owned)
        .or_else(|| {
            if saved_matches_provider {
                saved.as_ref().map(|s| s.config.base_url.clone())
            } else {
                None
            }
        })
        .unwrap_or_else(|| default_base_url_for_provider(&provider).to_string());
    let api_key = p.api_key.filter(|k| !k.trim().is_empty()).or_else(|| {
        if saved_key_allowed {
            saved.and_then(|s| s.api_key)
        } else {
            None
        }
    });

    let allow_private = allow_private_urls(state.config.solo_mode);
    match classify_llm_probe(&provider) {
        LlmProbeKind::Vertex {
            protocol,
            catalog_provider,
        } => test_vertex_llm_route(
            protocol,
            catalog_provider,
            &base_url,
            api_key.as_deref(),
            allow_private,
        ),
        LlmProbeKind::Oasp => {
            crate::oasp_probe::test_oasp_llm_route(
                &base_url,
                api_key.as_deref(),
                allow_private,
                allow_http_models_fallback,
            )
            .await
        }
        LlmProbeKind::Anthropic => {
            let trimmed = base_url.trim().trim_end_matches('/');
            let trimmed = trimmed.strip_suffix("/messages").unwrap_or(trimmed);
            let url = if trimmed.ends_with("/models") {
                trimmed.to_string()
            } else if trimmed.ends_with("/v1") {
                format!("{trimmed}/models")
            } else {
                format!("{trimmed}/v1/models")
            };
            let client = build_safe_http_client(&url, allow_private, Duration::from_secs(10))
                .await
                .map_err(RpcError::permission_denied)?;
            let mut req = client.get(&url).header("anthropic-version", "2023-06-01");
            if let Some(key) = api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
                req = req.header("x-api-key", key);
            }
            Ok(send_models_probe(req, parse_openai_models).await)
        }
        LlmProbeKind::Gemini => {
            let trimmed = base_url.trim().trim_end_matches('/');
            let normalized = strip_legacy_gemini_openai_suffix(trimmed);
            let url = if normalized.ends_with("/models") {
                normalized.to_string()
            } else if url::Url::parse(normalized).is_ok_and(|u| {
                u.host_str()
                    .is_some_and(|h| h.eq_ignore_ascii_case("generativelanguage.googleapis.com"))
                    && matches!(u.path(), "" | "/")
            }) {
                format!("{normalized}/v1beta/models")
            } else {
                format!("{normalized}/models")
            };
            let client = build_safe_http_client(&url, allow_private, Duration::from_secs(10))
                .await
                .map_err(RpcError::permission_denied)?;
            let mut req = client.get(&url);
            if let Some(key) = api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
                req = req.header("x-goog-api-key", key);
            }
            Ok(send_models_probe(req, parse_gemini_models).await)
        }
        LlmProbeKind::OpenAi => {
            let url = format!("{}/models", base_url.trim().trim_end_matches('/'));
            let client = build_safe_http_client(&url, allow_private, Duration::from_secs(10))
                .await
                .map_err(RpcError::permission_denied)?;
            let mut req = client.get(&url);
            if let Some(key) = api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
                req = req.bearer_auth(key);
            }
            Ok(send_models_probe(req, parse_openai_models).await)
        }
    }
}
