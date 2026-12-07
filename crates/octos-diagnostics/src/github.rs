//! Minimal **blocking** GitHub Releases client for `update --check` and the
//! `doctor` network category (Stage 2). Behind the `github` feature → `reqwest`.
//!
//! Ported, product-agnostic, from octoscode's `cmd/github.rs`: a plain blocking
//! `reqwest` GET against the public Releases API. No auth is required for public
//! repos, but the product's token env var (`spec.github_token_env`) is honored
//! when set to dodge the unauthenticated rate limit — optional, never a hard
//! requirement.
//!
//! Stage 2 is **read + plan only**: [`latest_release`] fetches the newest
//! release, [`reachability`] probes `api.github.com`, and [`update_check`]
//! threads the result through the pure Stage-1 [`crate::plan`]. NOTHING here
//! mutates a binary — self-update is Stage 3.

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

/// The release info `update --check`/`doctor` care about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// Version with any leading `v` stripped, e.g. `0.1.2`.
    pub version: String,
    /// The raw release tag, e.g. `v0.1.2`.
    pub tag: String,
    /// `browser_download_url` of the asset matching this host's triple, if the
    /// release published one. `None` when no matching asset is present (a
    /// package-manager install never needs it).
    pub asset_url: Option<String>,
}

/// Result of the `api.github.com` reachability probe used by `doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reachability {
    /// `api.github.com` answered successfully (or with a benign rate-limit;
    /// see [`Reachability::reason`] semantics — a 403 is folded into
    /// `Unreachable` only for connectivity, never for planning).
    Reachable,
    /// Not reachable, or answered with an error/rate-limit status. `reason`
    /// carries a short human-readable cause (network error or `HTTP <status>`).
    Unreachable { reason: String },
}

/// The platform target triple for asset selection, derived from the compile
/// target (`std::env::consts::{OS, ARCH}`). Mirrors the cargo-dist asset names
/// (`<prefix>-<triple>`). Unknown OS/arch combinations fall back to a
/// best-effort `<arch>-unknown-<os>` so selection degrades gracefully rather
/// than panicking.
pub fn host_target_triple() -> String {
    let arch = std::env::consts::ARCH; // e.g. "aarch64", "x86_64"
    match std::env::consts::OS {
        "macos" => format!("{arch}-apple-darwin"),
        "linux" => format!("{arch}-unknown-linux-gnu"),
        "windows" => format!("{arch}-pc-windows-msvc"),
        other => format!("{arch}-unknown-{other}"),
    }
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

/// Fetch the latest published release for `spec.github_repo` from the public
/// GitHub Releases API, honoring the spec's token env var when set.
pub fn latest_release(spec: &ProductSpec) -> Result<ReleaseInfo> {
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
    parse_release(&payload, spec)
}

/// Pure parser: turn a GitHub `/releases/latest` JSON payload into a
/// [`ReleaseInfo`], selecting the asset whose name matches this host's triple.
/// Network-free so it is unit-testable against a fixture (no live github.com).
pub fn parse_release(payload: &serde_json::Value, spec: &ProductSpec) -> Result<ReleaseInfo> {
    let tag = payload["tag_name"]
        .as_str()
        .ok_or_else(|| eyre!("release payload is missing `tag_name`"))?
        .to_string();
    let version = tag.strip_prefix('v').unwrap_or(&tag).to_string();

    // Asset selection: the cargo-dist asset is `<prefix>-<triple>` plus an
    // archive extension (`.tar.gz`/`.zip`). Match the exact name — a prefix
    // match lets a sibling (`.tar.gz.sha256`) or decoy asset shadow the real
    // bundle, which becomes load-bearing once a driver verifies downloads.
    let wanted = spec.asset_selector.asset_name(&host_target_triple());
    let wanted_tar = format!("{wanted}.tar.gz");
    let wanted_zip = format!("{wanted}.zip");
    let asset_url = payload["assets"].as_array().and_then(|assets| {
        assets
            .iter()
            .filter_map(|a| {
                let name = a["name"].as_str()?;
                let url = a["browser_download_url"].as_str()?;
                Some((name, url))
            })
            .find(|(name, _)| name == &wanted_tar || name == &wanted_zip)
            .map(|(_, url)| url.to_string())
    });

    Ok(ReleaseInfo {
        version,
        tag,
        asset_url,
    })
}

/// Fetch the latest release and produce an [`UpdatePlan`] via the pure Stage-1
/// [`plan`]. NO mutation: this only decides what *should* happen given the
/// current version (from `spec.current_version`), the fetched latest, and the
/// install `method`. The caller (Stage 3 driver) executes the plan.
pub fn update_check(spec: &ProductSpec, method: &InstallMethod) -> Result<UpdatePlan> {
    let latest = latest_release(spec)?;
    Ok(plan(&spec.current_version, &latest.version, method, spec))
}
