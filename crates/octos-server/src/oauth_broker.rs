//! Optional stateless PKCE-preserving OAuth Broker router (`/v1/oauth/*`).
//!
//! Activated when `OCTOS_ENABLE_OAUTH_BROKER=1`. Stores ZERO user tokens:
//! - Holds operator-configured provider `client_id` + `client_secret` via env vars
//!   (`OCTOS_BROKER_GOOGLE_CLIENT_ID/SECRET`, `OCTOS_BROKER_GITHUB_CLIENT_ID/SECRET`,
//!   `OCTOS_BROKER_SLACK_CLIENT_ID/SECRET`, `OCTOS_BROKER_FEISHU_CLIENT_ID/SECRET`).
//! - Signs `broker_state` with HMAC-SHA256 (`OCTOS_OAUTH_BROKER_STATE_KEY`), validates
//!   `return_uri` against loopback `/oauth/mcp/callback` or allowlisted HTTPS origins,
//!   and relays `code` + `local_state` back to the user's local Octos server.

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use crate::im::crypto::{ct_eq, hex_lower, hmac_sha256};

#[derive(Debug, Clone)]
struct BrokerProviderSpec {
    id: &'static str,
    authorize_url: &'static str,
    token_url: &'static str,
    client_id: String,
    client_secret: String,
}

fn load_provider(provider: &str) -> Option<BrokerProviderSpec> {
    let key = provider.trim().to_ascii_lowercase();
    let (id, auth_url, token_url, env_prefix) = match key.as_str() {
        "google" => (
            "google",
            "https://accounts.google.com/o/oauth2/v2/auth",
            "https://oauth2.googleapis.com/token",
            "OCTOS_BROKER_GOOGLE",
        ),
        "github" => (
            "github",
            "https://github.com/login/oauth/authorize",
            "https://github.com/login/oauth/access_token",
            "OCTOS_BROKER_GITHUB",
        ),
        "slack" => (
            "slack",
            "https://slack.com/oauth/v2/authorize",
            "https://slack.com/api/oauth.v2.access",
            "OCTOS_BROKER_SLACK",
        ),
        "feishu" => (
            "feishu",
            "https://open.feishu.cn/open-apis/authen/v1/authorize",
            "https://open.feishu.cn/open-apis/authen/v2/oauth/token",
            "OCTOS_BROKER_FEISHU",
        ),
        _ => return None,
    };
    let client_id = std::env::var(format!("{env_prefix}_CLIENT_ID"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    let client_secret = std::env::var(format!("{env_prefix}_CLIENT_SECRET"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    Some(BrokerProviderSpec {
        id,
        authorize_url: auth_url,
        token_url,
        client_id,
        client_secret,
    })
}

fn broker_public_base() -> Option<String> {
    std::env::var("OCTOS_OAUTH_BROKER_PUBLIC_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| s.starts_with("https://") || s.starts_with("http://127.0.0.1"))
}

fn broker_state_key() -> Option<String> {
    std::env::var("OCTOS_OAUTH_BROKER_STATE_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| s.len() >= 16)
}

#[derive(Debug, Serialize, Deserialize)]
struct SignedStatePayload {
    return_uri: String,
    local_state: String,
    provider: String,
    exp: i64,
}

fn sign_state(payload: &SignedStatePayload, key: &str) -> Result<String, String> {
    let raw = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&raw);
    let mac = hex_lower(&hmac_sha256(key.as_bytes(), b64.as_bytes()));
    Ok(format!("{b64}.{mac}"))
}

fn verify_state(token: &str, key: &str) -> Result<SignedStatePayload, String> {
    let (b64, mac) = token
        .split_once('.')
        .ok_or_else(|| "malformed broker state".to_string())?;
    let expected = hex_lower(&hmac_sha256(key.as_bytes(), b64.as_bytes()));
    if !ct_eq(&expected, mac) {
        return Err("invalid broker state signature".into());
    }
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(b64)
        .map_err(|_| "invalid broker state encoding".to_string())?;
    let payload: SignedStatePayload =
        serde_json::from_slice(&raw).map_err(|_| "invalid broker state JSON".to_string())?;
    if payload.exp < chrono::Utc::now().timestamp() {
        return Err("broker state expired".into());
    }
    Ok(payload)
}

fn is_allowed_return_uri(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    if url.path() != "/oauth/mcp/callback" || url.query().is_some() || url.fragment().is_some() {
        return false;
    }
    let host = url.host_str().unwrap_or("");
    let loopback = matches!(host, "127.0.0.1" | "localhost" | "::1");
    if loopback && matches!(url.scheme(), "http" | "https") {
        return true;
    }
    if url.scheme() == "https" {
        return crate::auth::is_allowed_browser_origin(&url.origin().ascii_serialization());
    }
    false
}

#[derive(Debug, Deserialize)]
struct BrokerStartReq {
    provider: String,
    #[serde(default)]
    scopes: Option<String>,
    code_challenge: String,
    local_state: String,
    return_uri: String,
}

#[derive(Debug, Deserialize)]
struct BrokerCallbackQuery {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BrokerExchangeReq {
    provider: String,
    code: String,
    code_verifier: String,
}

#[derive(Debug, Deserialize)]
struct BrokerRefreshReq {
    provider: String,
    refresh_token: String,
}

async fn broker_providers() -> Json<Value> {
    let configured: Vec<&str> = ["google", "github", "slack", "feishu"]
        .into_iter()
        .filter(|p| load_provider(p).is_some())
        .collect();
    Json(json!({ "providers": configured }))
}

async fn broker_start(Json(req): Json<BrokerStartReq>) -> Response {
    let Some(spec) = load_provider(&req.provider) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "provider not configured on broker" })),
        )
            .into_response();
    };
    let (Some(base), Some(key)) = (broker_public_base(), broker_state_key()) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "broker public URL or state key not configured" })),
        )
            .into_response();
    };
    if !is_allowed_return_uri(&req.return_uri) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "return_uri is not an allowed Octos callback URL" })),
        )
            .into_response();
    }
    let state_payload = SignedStatePayload {
        return_uri: req.return_uri,
        local_state: req.local_state,
        provider: spec.id.to_string(),
        exp: chrono::Utc::now().timestamp() + 600,
    };
    let Ok(signed_state) = sign_state(&state_payload, &key) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "failed to sign broker state" })),
        )
            .into_response();
    };
    let callback_uri = format!("{base}/v1/oauth/callback/{}", spec.id);
    let Ok(mut auth_url) = Url::parse(spec.authorize_url) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    {
        let mut q = auth_url.query_pairs_mut();
        q.append_pair("response_type", "code");
        q.append_pair("client_id", &spec.client_id);
        q.append_pair("redirect_uri", &callback_uri);
        q.append_pair("code_challenge", &req.code_challenge);
        q.append_pair("code_challenge_method", "S256");
        q.append_pair("state", &signed_state);
        if spec.id == "google" {
            q.append_pair("access_type", "offline");
            q.append_pair("prompt", "consent");
        }
        if let Some(sc) = req.scopes.as_deref().filter(|s| !s.trim().is_empty()) {
            q.append_pair("scope", sc);
        }
    }
    Json(json!({
        "authorization_url": auth_url.to_string(),
        "broker_callback_uri": callback_uri,
        "provider": spec.id,
    }))
    .into_response()
}

async fn broker_callback(
    Path(provider): Path<String>,
    Query(q): Query<BrokerCallbackQuery>,
) -> Response {
    let Some(key) = broker_state_key() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "broker not configured").into_response();
    };
    let Some(state_tok) = q.state.as_deref() else {
        return (StatusCode::BAD_REQUEST, "missing state").into_response();
    };
    let Ok(payload) = verify_state(state_tok, &key) else {
        return (StatusCode::BAD_REQUEST, "invalid or expired state").into_response();
    };
    if payload.provider != provider || !is_allowed_return_uri(&payload.return_uri) {
        return (StatusCode::BAD_REQUEST, "provider or return_uri mismatch").into_response();
    }
    let Ok(mut dest) = Url::parse(&payload.return_uri) else {
        return (StatusCode::BAD_REQUEST, "invalid return_uri").into_response();
    };
    {
        let mut qp = dest.query_pairs_mut();
        qp.append_pair("state", &payload.local_state);
        if let Some(code) = q.code.as_deref() {
            qp.append_pair("code", code);
        }
        if let Some(err) = q.error.as_deref() {
            qp.append_pair("error", err);
        }
        if let Some(desc) = q.error_description.as_deref() {
            qp.append_pair("error_description", desc);
        }
    }
    Redirect::temporary(dest.as_str()).into_response()
}

fn encode_form(pairs: &[(&str, &str)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(k, v);
    }
    ser.finish()
}

async fn broker_exchange(Json(req): Json<BrokerExchangeReq>) -> Response {
    let (Some(spec), Some(base)) = (load_provider(&req.provider), broker_public_base()) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "provider not configured on broker" })),
        )
            .into_response();
    };
    let callback_uri = format!("{base}/v1/oauth/callback/{}", spec.id);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .unwrap_or_default();
    let body = encode_form(&[
        ("grant_type", "authorization_code"),
        ("code", req.code.as_str()),
        ("redirect_uri", callback_uri.as_str()),
        ("client_id", spec.client_id.as_str()),
        ("client_secret", spec.client_secret.as_str()),
        ("code_verifier", req.code_verifier.as_str()),
    ]);
    let resp = client
        .post(spec.token_url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await;
    match resp {
        Ok(r) => {
            let status =
                StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let body = r.text().await.unwrap_or_default();
            let val: Value =
                serde_json::from_str(&body).unwrap_or_else(|_| json!({ "error": body }));
            (status, Json(val)).into_response()
        }
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": err.without_url().to_string() })),
        )
            .into_response(),
    }
}

async fn broker_refresh(Json(req): Json<BrokerRefreshReq>) -> Response {
    let Some(spec) = load_provider(&req.provider) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "provider not configured on broker" })),
        )
            .into_response();
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .unwrap_or_default();
    let body = encode_form(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", req.refresh_token.as_str()),
        ("client_id", spec.client_id.as_str()),
        ("client_secret", spec.client_secret.as_str()),
    ]);
    let resp = client
        .post(spec.token_url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await;
    match resp {
        Ok(r) => {
            let status =
                StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let body = r.text().await.unwrap_or_default();
            let val: Value =
                serde_json::from_str(&body).unwrap_or_else(|_| json!({ "error": body }));
            (status, Json(val)).into_response()
        }
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": err.without_url().to_string() })),
        )
            .into_response(),
    }
}

pub fn oauth_broker_router() -> Router {
    Router::new()
        .route("/v1/oauth/providers", get(broker_providers))
        .route("/v1/oauth/start", post(broker_start))
        .route("/v1/oauth/callback/{provider}", get(broker_callback))
        .route("/v1/oauth/exchange", post(broker_exchange))
        .route("/v1/oauth/refresh", post(broker_refresh))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broker_state_roundtrip_and_tamper_rejection() {
        let key = "unit".repeat(8);
        let payload = SignedStatePayload {
            return_uri: "http://127.0.0.1:4173/oauth/mcp/callback".into(),
            local_state: "st_12345".into(),
            provider: "google".into(),
            exp: chrono::Utc::now().timestamp() + 300,
        };
        let signed = sign_state(&payload, &key).unwrap();
        let decoded = verify_state(&signed, &key).unwrap();
        assert_eq!(decoded.local_state, "st_12345");
        assert_eq!(decoded.provider, "google");
        assert!(verify_state(&format!("{signed}x"), &key).is_err());
        assert!(is_allowed_return_uri(
            "http://127.0.0.1:4173/oauth/mcp/callback"
        ));
        assert!(!is_allowed_return_uri(
            "https://evil.example/oauth/mcp/callback"
        ));
        assert!(!is_allowed_return_uri("http://127.0.0.1:4173/other"));
    }
}
