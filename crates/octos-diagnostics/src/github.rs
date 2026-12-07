//! Minimal **blocking** GitHub Releases client for `update --check` and the
//! `doctor` network category. Behind the `github` feature → `reqwest`.
//!
//! Plain blocking `reqwest` GET against the public Releases API. No auth is
//! required for public repos, but `spec.github_token_env` is honored when set
//! to avoid the unauthenticated rate limit. Read + plan only (no binary
//! mutation).

use std::time::Duration;

use eyre::{Result, WrapErr, eyre};

use crate::install_method::InstallMethod;
use crate::spec::ProductSpec;
use crate::update::{UpdatePlan, plan};

const API_BASE: &str = "https://api.github.com";
const TIMEOUT: Duration = Duration::from_secs(10);

/// User-Agent for GitHub API calls. The version is the *diagnostics* crate's
/// version — this identifies the HTTP client, not the product, so it is the one
/// legitimate `CARGO_PKG_VERSION` use here (the product version travels in
/// [`ProductSpec::current_version`]).
const USER_AGENT: &str = concat!("octos-diagnostics/", env!("CARGO_PKG_VERSION"));

/// Result of the `api.github.com` reachability probe used by `doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reachability {
    /// `api.github.com` answered successfully.
    Reachable,
    /// Not reachable, or answered with an error/rate-limit status. `reason`
    /// carries a short human-readable cause (network error or `HTTP <status>`).
    Unreachable { reason: String },
}

fn client() -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(TIMEOUT)
        .build()
        .wrap_err("failed to build HTTP client")
}

/// The product's GitHub token from its configured env var, if set and non-blank.
/// Optional — used only to dodge the unauthenticated rate limit.
fn token(spec: &ProductSpec) -> Option<String> {
    let var = spec.github_token_env.as_deref()?;
    std::env::var(var).ok().filter(|t| !t.trim().is_empty())
}

fn authed(
    req: reqwest::blocking::RequestBuilder,
    spec: &ProductSpec,
) -> reqwest::blocking::RequestBuilder {
    let req = req
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28");
    match token(spec) {
        Some(t) => req.bearer_auth(t),
        None => req,
    }
}

/// Whether `api.github.com` is reachable (a cheap GET against the API root).
/// Used by `doctor`'s network check. Any non-success status (including a 403
/// rate-limit) or transport error becomes [`Reachability::Unreachable`] with a
/// short reason — `doctor` renders this as a WARN, never a hard failure.
pub fn reachability(spec: &ProductSpec) -> Reachability {
    let client = match client() {
        Ok(c) => c,
        Err(_) => {
            return Reachability::Unreachable {
                reason: "failed to build HTTP client".into(),
            };
        }
    };
    match authed(client.get(API_BASE), spec).send() {
        Ok(resp) if resp.status().is_success() => Reachability::Reachable,
        Ok(resp) if resp.status().as_u16() == 403 => Reachability::Unreachable {
            reason: "rate-limited (HTTP 403)".into(),
        },
        Ok(resp) => Reachability::Unreachable {
            reason: format!("HTTP {}", resp.status()),
        },
        Err(err) => Reachability::Unreachable {
            reason: err.to_string(),
        },
    }
}

/// Fetch the latest published release tag for `spec.github_repo` and produce an
/// [`UpdatePlan`] (read + plan only, no mutation).
pub fn update_check(spec: &ProductSpec, method: &InstallMethod) -> Result<UpdatePlan> {
    let client = client()?;
    let url = format!("{API_BASE}/repos/{}/releases/latest", spec.github_repo);
    let resp = authed(client.get(&url), spec)
        .send()
        .wrap_err("failed to reach api.github.com")?;
    let status = resp.status();
    if !status.is_success() {
        return Err(eyre!(
            "GitHub returned {status} for the latest {} release",
            spec.package_name
        ));
    }
    let payload: serde_json::Value = resp
        .json()
        .wrap_err("failed to decode GitHub release payload")?;
    let tag = payload["tag_name"]
        .as_str()
        .ok_or_else(|| eyre!("release payload is missing `tag_name`"))?;
    let latest_version = tag.strip_prefix('v').unwrap_or(tag);
    Ok(plan(&spec.current_version, latest_version, method, spec))
}
