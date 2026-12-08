//! Generic GitHub REST v3 and self-hosted Gitea REST v1 Pull Request and CI
//! status HTTP client (N191, `UPCR-2026-N191`).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use super::remote_git::{
    ForgeKind, ResolvedToken, build_pinned_client, is_safe_segment, scrub_secret,
    validate_branch_name, validate_forge_api_url,
};

#[derive(Debug, Clone)]
pub struct CreatePrRequest {
    pub forge: ForgeKind,
    pub api_base_url: String,
    pub owner: String,
    pub repo: String,
    pub head: String,
    pub base: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PullRequestInfo {
    pub forge: ForgeKind,
    pub number: u64,
    pub url: String,
    pub title: String,
    pub state: String,
    pub draft: bool,
    pub mergeable: Option<bool>,
    pub head: String,
    pub base: String,
    pub head_sha: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckItem {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub details_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChecksSummary {
    pub state: String,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub pending: usize,
    pub items: Vec<CheckItem>,
}

#[derive(Debug, Clone)]
pub struct PrStatusRequest {
    pub forge: ForgeKind,
    pub api_base_url: String,
    pub owner: String,
    pub repo: String,
    pub pr_number: Option<u64>,
    pub head_branch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrStatusResult {
    pub pr: Option<PullRequestInfo>,
    pub checks: ChecksSummary,
}

fn api_endpoint(base: &Url, forge: ForgeKind, suffix: &str) -> String {
    let b = base.as_str().trim_end_matches('/');
    match forge {
        ForgeKind::GitHub => format!("{b}{suffix}"),
        ForgeKind::Gitea if b.ends_with("/api/v1") => format!("{b}{suffix}"),
        ForgeKind::Gitea => format!("{b}/api/v1{suffix}"),
    }
}

fn apply_auth(
    b: reqwest::RequestBuilder,
    forge: ForgeKind,
    token: Option<&ResolvedToken>,
) -> reqwest::RequestBuilder {
    let b = match forge {
        ForgeKind::GitHub => b
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28"),
        ForgeKind::Gitea => b.header("Accept", "application/json"),
    };
    match (forge, token) {
        (ForgeKind::GitHub, Some(t)) => b.bearer_auth(t.as_str()),
        (ForgeKind::Gitea, Some(t)) => b.header("Authorization", format!("token {}", t.as_str())),
        (_, None) => b,
    }
}

fn parse_pr_json(forge: ForgeKind, v: &Value) -> Result<PullRequestInfo, String> {
    let ptr = |p: &str| {
        v.pointer(p)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let field = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    Ok(PullRequestInfo {
        forge,
        number: v
            .get("number")
            .and_then(Value::as_u64)
            .ok_or("Forge PR response missing number")?,
        url: v
            .get("html_url")
            .or_else(|| v.get("url"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        title: field("title"),
        state: v
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned(),
        draft: v.get("draft").and_then(Value::as_bool).unwrap_or(false),
        mergeable: v.get("mergeable").and_then(Value::as_bool),
        head: ptr("/head/ref"),
        base: ptr("/base/ref"),
        head_sha: ptr("/head/sha"),
    })
}

pub fn summarize_checks(items: Vec<CheckItem>) -> ChecksSummary {
    let (mut passed, mut failed, mut pending) = (0, 0, 0);
    for item in &items {
        let st = item
            .conclusion
            .as_deref()
            .unwrap_or(item.status.as_str())
            .to_ascii_lowercase();
        match st.as_str() {
            "success" | "neutral" | "skipped" => passed += 1,
            "failure" | "error" | "timed_out" | "cancelled" | "action_required" => failed += 1,
            _ => pending += 1,
        }
    }
    let total = items.len();
    let state = if total == 0 {
        "none"
    } else if failed > 0 {
        "failing"
    } else if pending > 0 {
        "pending"
    } else {
        "passing"
    }
    .to_owned();
    ChecksSummary {
        state,
        total,
        passed,
        failed,
        pending,
        items,
    }
}

async fn fetch_json_opt(
    client: &reqwest::Client,
    forge: ForgeKind,
    endpoint: &str,
    token: Option<&ResolvedToken>,
) -> Result<Option<Value>, String> {
    let resp = apply_auth(client.get(endpoint), forge, token)
        .send()
        .await
        .map_err(|e| scrub_secret(&format!("Forge GET failed: {e}"), token))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| scrub_secret(&format!("Forge response read: {e}"), token))?;
    if !status.is_success() {
        return Err(format!(
            "Forge GET HTTP {}: {}",
            status.as_u16(),
            scrub_secret(&body, token)
        ));
    }
    serde_json::from_str(&body)
        .map(Some)
        .map_err(|e| format!("Invalid forge JSON: {e}"))
}

pub async fn create_pull_request(
    req: &CreatePrRequest,
    token: &ResolvedToken,
    allowed_private_hosts: &[String],
) -> Result<PullRequestInfo, String> {
    if !is_safe_segment(&req.owner) || !is_safe_segment(&req.repo) {
        return Err("Invalid repository owner or name".to_owned());
    }
    let head = validate_branch_name(&req.head)?;
    let base = validate_branch_name(&req.base)?;
    let title = req.title.trim();
    if title.is_empty() {
        return Err("Pull request title is required".to_owned());
    }
    let (base_url, host, _, addrs) =
        validate_forge_api_url(&req.api_base_url, allowed_private_hosts).await?;
    let client = build_pinned_client(&host, &addrs)?;
    let ep = api_endpoint(
        &base_url,
        req.forge,
        &format!("/repos/{}/{}/pulls", req.owner, req.repo),
    );
    let payload = match req.forge {
        ForgeKind::GitHub => json!({
            "title": title, "body": req.body, "head": head, "base": base, "draft": req.draft
        }),
        ForgeKind::Gitea => json!({
            "title": title, "body": req.body, "head": head, "base": base
        }),
    };
    let resp = apply_auth(client.post(&ep), req.forge, Some(token))
        .json(&payload)
        .send()
        .await
        .map_err(|e| scrub_secret(&format!("Forge PR create failed: {e}"), Some(token)))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| scrub_secret(&format!("Forge response read: {e}"), Some(token)))?;
    if !status.is_success() {
        return Err(format!(
            "Forge PR create HTTP {}: {}",
            status.as_u16(),
            scrub_secret(&body, Some(token))
        ));
    }
    let val: Value = serde_json::from_str(&body).map_err(|e| format!("Invalid forge JSON: {e}"))?;
    parse_pr_json(req.forge, &val)
}

pub async fn get_pull_request_status(
    req: &PrStatusRequest,
    token: Option<&ResolvedToken>,
    allowed_private_hosts: &[String],
) -> Result<PrStatusResult, String> {
    if !is_safe_segment(&req.owner) || !is_safe_segment(&req.repo) {
        return Err("Invalid repository owner or name".to_owned());
    }
    let (base_url, host, _, addrs) =
        validate_forge_api_url(&req.api_base_url, allowed_private_hosts).await?;
    let client = build_pinned_client(&host, &addrs)?;
    let (forge, owner, repo) = (req.forge, req.owner.as_str(), req.repo.as_str());
    let pr = if let Some(num) = req.pr_number {
        let ep = api_endpoint(
            &base_url,
            forge,
            &format!("/repos/{owner}/{repo}/pulls/{num}"),
        );
        match fetch_json_opt(&client, forge, &ep, token).await? {
            Some(v) => Some(parse_pr_json(forge, &v)?),
            None => None,
        }
    } else if let Some(branch) = req.head_branch.as_deref() {
        let branch = validate_branch_name(branch)?;
        let suffix = match forge {
            ForgeKind::GitHub => {
                format!("/repos/{owner}/{repo}/pulls?state=open&head={owner}:{branch}")
            }
            ForgeKind::Gitea => format!("/repos/{owner}/{repo}/pulls?state=open"),
        };
        let ep = api_endpoint(&base_url, forge, &suffix);
        fetch_json_opt(&client, forge, &ep, token)
            .await?
            .and_then(|v| v.as_array().cloned())
            .and_then(|arr| {
                arr.into_iter()
                    .filter_map(|x| parse_pr_json(forge, &x).ok())
                    .find(|p| p.head == branch)
            })
    } else {
        None
    };
    let Some(pr) = pr else {
        return Ok(PrStatusResult {
            pr: None,
            checks: summarize_checks(Vec::new()),
        });
    };
    let mut items = Vec::new();
    if !pr.head_sha.is_empty() && is_safe_segment(&pr.head_sha) {
        if forge == ForgeKind::GitHub {
            let ep = api_endpoint(
                &base_url,
                forge,
                &format!("/repos/{owner}/{repo}/commits/{}/check-runs", pr.head_sha),
            );
            if let Some(val) = fetch_json_opt(&client, forge, &ep, token).await?
                && let Some(runs) = val.get("check_runs").and_then(Value::as_array)
            {
                for r in runs {
                    items.push(CheckItem {
                        name: r
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("check")
                            .to_owned(),
                        status: r
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                            .to_owned(),
                        conclusion: r
                            .get("conclusion")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        details_url: r
                            .get("html_url")
                            .or_else(|| r.get("details_url"))
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                    });
                }
            }
        }
        let ep = api_endpoint(
            &base_url,
            forge,
            &format!("/repos/{owner}/{repo}/commits/{}/status", pr.head_sha),
        );
        if let Some(val) = fetch_json_opt(&client, forge, &ep, token).await?
            && let Some(statuses) = val.get("statuses").and_then(Value::as_array)
        {
            for st in statuses {
                let s = st
                    .get("state")
                    .or_else(|| st.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("pending")
                    .to_owned();
                items.push(CheckItem {
                    name: st
                        .get("context")
                        .and_then(Value::as_str)
                        .unwrap_or("status")
                        .to_owned(),
                    status: s.clone(),
                    conclusion: Some(s),
                    details_url: st
                        .get("target_url")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                });
            }
        }
    }
    Ok(PrStatusResult {
        pr: Some(pr),
        checks: summarize_checks(items),
    })
}
