//! OASP route reachability probe and model discovery over `ws://`, `wss://`,
//! `http://`, `https://`, and `unix://` using the real `OASP/1.0-draft` `oasp/hello`
//! handshake plus companion `/v1/models` lookup when advertised.

use std::collections::BTreeSet;
use std::time::Duration;

use oasp_sdk::{ClientInfo, HelloParams, Modality, OaspClient, OaspEndpoint, PROFILE_SEMANTIC_V1};
use octos_ui_protocol::{ProfileLlmTestResult, RpcError};
use serde_json::{Value, json};

use crate::mcp::{
    MAX_PROBE_RESPONSE_BYTES, build_safe_http_client, read_bounded_response_bytes,
    validate_llm_base_url_static, validate_oasp_endpoint,
};
use crate::rpc::parse_openai_models;

const OASP_PROBE_TIMEOUT: Duration = Duration::from_secs(6);

/// Verify an OASP endpoint via real `oasp/hello` handshake (validating transport, TLS,
/// bearer auth, and advertised models) and query companion `/v1/models` when `hello.models`
/// is empty. Reuses `validate_oasp_endpoint` for SSRF / IP-pinning parity with runtime turns.
pub async fn test_oasp_llm_route(
    base_url: &str,
    api_key: Option<&str>,
    allow_private: bool,
    allow_http_models_fallback: bool,
) -> Result<ProfileLlmTestResult, RpcError> {
    validate_llm_base_url_static("oasp", base_url, allow_private)
        .map_err(RpcError::permission_denied)?;

    let validated_url = match validate_oasp_endpoint(base_url.trim(), allow_private).await {
        Ok(url) => url,
        Err(msg) if msg.starts_with("failed to resolve host") => {
            return Ok(ProfileLlmTestResult {
                ok: false,
                status_code: None,
                message: Some(msg),
                models: Vec::new(),
            });
        }
        Err(msg) => return Err(RpcError::permission_denied(msg)),
    };

    let cleaned_key = api_key
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(ToOwned::to_owned);
    let endpoint = OaspEndpoint::parse(&validated_url, cleaned_key.clone())
        .map_err(|err| RpcError::invalid_params(format!("invalid OASP endpoint: {err}")))?;

    let hello = HelloParams {
        client: Some(ClientInfo {
            name: "octos-server-probe".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        }),
        ..HelloParams::default()
    };

    let mut discovered = BTreeSet::new();
    match OaspClient::connect_with_timeout(endpoint.clone(), hello, OASP_PROBE_TIMEOUT).await {
        Ok(client) => {
            let models = &client.hello().models;
            for model in models {
                let id = model.id.trim();
                if !id.is_empty() && matches!(model.modality, Modality::Llm | Modality::Vlm) {
                    discovered.insert(id.to_string());
                }
            }
            let protocol = client.hello().protocol.clone();
            let has_semantic_v1 = client
                .hello()
                .accepted_profiles
                .iter()
                .any(|p| p == PROFILE_SEMANTIC_V1);
            client.close();

            if models.is_empty()
                && let Some(origin) = endpoint.http_origin()
                && let Ok(http_models) =
                    probe_companion_models(&origin, cleaned_key.as_deref(), allow_private).await
            {
                for m in http_models {
                    discovered.insert(m);
                }
            }

            let message = if protocol.is_empty() {
                None
            } else if has_semantic_v1 {
                Some(format!(
                    "OASP handshake verified ({protocol}, {PROFILE_SEMANTIC_V1})"
                ))
            } else {
                Some(format!("OASP handshake verified ({protocol})"))
            };
            Ok(ProfileLlmTestResult {
                ok: true,
                status_code: Some(200),
                message,
                models: discovered.into_iter().collect(),
            })
        }
        Err(err) => {
            let original_scheme = url::Url::parse(base_url.trim())
                .ok()
                .map(|u| u.scheme().to_ascii_lowercase());
            if allow_http_models_fallback
                && matches!(original_scheme.as_deref(), Some("http" | "https"))
                && let Some(origin) = endpoint.http_origin()
                && let Ok(http_models) =
                    probe_companion_models(&origin, cleaned_key.as_deref(), allow_private).await
                && !http_models.is_empty()
            {
                return Ok(ProfileLlmTestResult {
                    ok: true,
                    status_code: Some(200),
                    message: None,
                    models: http_models,
                });
            }
            Ok(ProfileLlmTestResult {
                ok: false,
                status_code: None,
                message: Some(format!("failed to connect to OASP endpoint: {err}")),
                models: Vec::new(),
            })
        }
    }
}

async fn probe_companion_models(
    http_origin: &str,
    api_key: Option<&str>,
    allow_private: bool,
) -> Result<Vec<String>, RpcError> {
    let models_url = format!("{}/v1/models", http_origin.trim_end_matches('/'));
    let client = build_safe_http_client(&models_url, allow_private, Duration::from_secs(5))
        .await
        .map_err(RpcError::permission_denied)?;
    let mut req = client.get(&models_url);
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| RpcError::invalid_params(e.to_string()))?;
    if !resp.status().is_success() {
        return Ok(Vec::new());
    }
    let bytes = read_bounded_response_bytes(resp, MAX_PROBE_RESPONSE_BYTES)
        .await
        .map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
    Ok(parse_openai_models(&body))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn unix_oasp_probe_verifies_hello_and_enforces_private_gate() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("oasp.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut lines = BufReader::new(r).lines();
            if let Some(line) = lines.next_line().await.unwrap() {
                let req: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(req["method"], "oasp/hello");
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {
                        "protocol": "oasp/1.0-draft",
                        "models": [{ "id": "DeepSeek-V4.1-Flash" }],
                        "capabilities": {}
                    }
                });
                w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                w.flush().await.unwrap();
            }
        });

        let unix_url = format!("unix://{}", sock_path.display());

        // Non-solo (!allow_private) fails closed before connecting.
        let denied = test_oasp_llm_route(&unix_url, None, false, false).await;
        assert!(denied.is_err());

        // Solo (allow_private) completes real oasp/hello over Unix domain socket.
        let res = test_oasp_llm_route(&unix_url, None, true, false)
            .await
            .unwrap();
        assert!(res.ok, "unexpected failure: {:?}", res.message);
        assert_eq!(res.models, vec!["DeepSeek-V4.1-Flash".to_string()]);
        srv.await.unwrap();
    }
}
