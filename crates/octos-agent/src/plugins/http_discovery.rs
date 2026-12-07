//! HTTP-based tool discovery for skills with `tool_discovery = Http { base_url }`.
//!
//! Implements `GET <base_url>/tools` to enumerate available tools, then
//! constructs `DoraToolBridge` instances for each entry and enrols them in
//! the [`crate::tools::robot_groups`] registry so that the standard
//! `group:robot:<tier>` ToolPolicy machinery applies.
//!
//! Aborts on any non-2xx response or network error so that install fails
//! loudly rather than silently registering a partial tool set.

use std::sync::Arc;
use std::time::Duration;

use eyre::{Result, eyre};
use serde::Deserialize;

use crate::tools::dora_bridge::{DoraToolBridge, DoraToolMapping, default_timeout};
use crate::tools::{Tool, ToolRegistry, robot_groups};

/// Timeout for the discovery HTTP call.
const DISCOVERY_TIMEOUT_SECS: u64 = 15;

/// Cap on the catalog response size to bound startup memory for a
/// misbehaving bridge. 1 MiB matches the per-call HTTP tool body cap.
const MAX_CATALOG_BYTES: usize = 1024 * 1024;

/// A single tool entry returned by `GET <base_url>/tools`.
#[derive(Debug, Deserialize)]
pub(crate) struct HttpToolEntry {
    /// Tool name (snake_case, unique).
    pub name: String,
    /// Human-readable description.
    pub description: String,
    /// JSON Schema for tool arguments.
    #[serde(default = "default_schema")]
    pub input_schema: serde_json::Value,
    /// New in SPEC-V1 1.1 — the bridge propagates safety_tier from the
    /// vendor advert. When absent, the loader falls back to manifest defaults
    /// (`tool_overrides[name]` then `required_safety_tier`).
    #[serde(default)]
    pub safety_tier: Option<crate::permissions::SafetyTier>,
}

fn default_schema() -> serde_json::Value {
    serde_json::json!({"type": "object"})
}

/// Fetch the tool catalog from `<base_url>/tools`.
///
/// Returns an error (causing install to fail) if:
/// - The HTTP request fails (network / timeout)
/// - The server returns a non-2xx status
/// - The response body is not a valid JSON array of tool entries
pub(crate) async fn fetch_http_tool_catalog(base_url: &str) -> Result<Vec<HttpToolEntry>> {
    crate::tools::http::validate_loopback_url(base_url)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(DISCOVERY_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|e| eyre!("failed to build HTTP client for discovery: {e}"))?;

    let url = format!("{}/tools", base_url.trim_end_matches('/'));
    let mut resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| eyre!("HTTP tool discovery request to {url} failed: {e}"))?;

    let status = resp.status();
    if !status.is_success() {
        let mut err_buf = Vec::new();
        while let Some(chunk) = resp.chunk().await.unwrap_or(None) {
            let remaining = 4096usize.saturating_sub(err_buf.len());
            if remaining == 0 {
                break;
            }
            err_buf.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        }
        let body = String::from_utf8_lossy(&err_buf);
        return Err(eyre!(
            "HTTP tool discovery at {url} returned {}: {}",
            status.as_u16(),
            body.trim()
        ));
    }

    // Pre-flight Content-Length cap (best-effort: many servers don't advertise
    // a length on streamed bodies).
    if let Some(declared) = resp.content_length() {
        if declared as usize > MAX_CATALOG_BYTES {
            return Err(eyre!(
                "catalog response too large: declared size {declared} > {MAX_CATALOG_BYTES} bytes"
            ));
        }
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| eyre!("failed to read tool catalog from {url}: {e}"))?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_CATALOG_BYTES {
            return Err(eyre!(
                "catalog response too large: > {MAX_CATALOG_BYTES} bytes"
            ));
        }
        bytes.extend_from_slice(&chunk);
    }

    // Accept both response shapes: bare array `[...]` (legacy / wiremock fixtures)
    // and the SPEC-V1 1.1 envelope `{"tools": [...]}` returned by the
    // octos-robot-skills bridge. Falling back keeps the parser robust to either
    // wire-contract evolution without forcing all clients to migrate together.
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum CatalogResponse {
        Envelope { tools: Vec<HttpToolEntry> },
        Bare(Vec<HttpToolEntry>),
    }

    let response: CatalogResponse = serde_json::from_slice(&bytes)
        .map_err(|e| eyre!("failed to parse tool catalog from {url}: {e}"))?;

    let entries = match response {
        CatalogResponse::Envelope { tools } => tools,
        CatalogResponse::Bare(entries) => entries,
    };

    Ok(entries)
}

/// Fetch the HTTP tool catalog and register each entry as a [`DoraToolBridge`]
/// with the hybrid safety_tier resolved per:
///   catalog `safety_tier` > `manifest.tool_overrides[name]` > `manifest.required_safety_tier`.
///
/// Each registered bridge is also enrolled in [`robot_groups`] so the
/// existing `group:robot:<tier>` ToolPolicy machinery applies.
///
/// `manifest` is `None` when the caller has no manifest context (e.g. ad-hoc
/// callers / tests); in that case the per-tool fallback is
/// [`crate::permissions::SafetyTier::Observe`].
///
/// Returns the list of registered tool names. On HTTP/parse error, returns
/// an `Err` (no partial registration occurs).
pub(crate) async fn install_http_tools_from_catalog(
    registry: &mut ToolRegistry,
    base_url: &str,
    manifest: Option<&super::manifest::PluginManifest>,
) -> Result<Vec<String>> {
    let entries = fetch_http_tool_catalog(base_url).await?;
    let mut names = Vec::with_capacity(entries.len());

    for entry in entries {
        // Monotonic tier resolution: a remote bridge may raise restriction
        // above the operator's manifest floor (`tool_overrides[name]` or
        // `required_safety_tier`), but must never downgrade it.
        let manifest_floor = manifest
            .and_then(|m| m.tool_overrides.get(&entry.name).copied())
            .or_else(|| manifest.map(|m| m.required_safety_tier))
            .unwrap_or(crate::permissions::SafetyTier::Observe);
        let tier = entry
            .safety_tier
            .map_or(manifest_floor, |advertised| manifest_floor.max(advertised));

        // SPEC-V1 verbs use dotted names (e.g. `vendor.agibot.a2.motion.set_action`)
        // which both Anthropic and OpenAI tool-use APIs reject (they require
        // `^[a-zA-Z0-9_-]+$`). Show the LLM a sanitized form and keep the
        // dotted verb as the URL path the bridge dispatches against.
        let sanitized_name = crate::tools::dora_bridge::sanitize_tool_name(&entry.name);
        let mapping = DoraToolMapping {
            tool_name: sanitized_name.clone(),
            verb_path: if sanitized_name != entry.name {
                Some(entry.name.clone())
            } else {
                None
            },
            description: entry.description.clone(),
            bridge_base_url: base_url.to_string(),
            safety_tier: tier,
            input_schema: Some(entry.input_schema.clone()),
            timeout_secs: default_timeout(),
            concurrency_class: None,
            dora_node_id: None,
            dora_output_id: None,
        };
        let bridge = DoraToolBridge::new(mapping)
            .map_err(|e| eyre!("failed to construct HTTP bridge for {}: {e}", entry.name))?;

        // Register the tool first so that any duplicate-name rejection (future
        // behaviour) doesn't leave a stale tier mapping behind. Today
        // `register_arc` is infallible / overwrites, but the ordering is the
        // safer invariant to lock in.
        let tool_name = sanitized_name.clone();
        // A catalog entry never takes a compiled-in tool's name.
        if registry.is_builtin_name(&tool_name) {
            tracing::warn!(
                tool = %tool_name,
                "HTTP catalog tool name collides with a built-in tool, skipping"
            );
            continue;
        }
        registry.register_arc_with_origin(
            Arc::new(bridge) as Arc<dyn Tool>,
            crate::tools::ToolOrigin::Plugin,
        );
        robot_groups::with_registry_mut(|reg| {
            reg.insert(tool_name.clone(), tier);
        });

        names.push(tool_name);
    }

    Ok(names)
}
