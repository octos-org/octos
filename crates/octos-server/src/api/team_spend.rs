//! Team spend OUP RPCs (`team.spend.v1`) and runtime provider billing hook (N185).
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use eyre::{Result, ensure, eyre};
use octos_core::SessionKey;
use octos_llm::openai::OpenAiBilling;
use octos_store::team_auth::TeamAuthError;
use octos_store::team_auth_ops::TeamActor;
use octos_store::team_spend::{
    TeamAttemptRequest, TeamAttemptSettlement, TeamSpendAdmission, TeamUsageInput,
};
use octos_store::team_spend_ops::{TeamSpendLimitPatch, TeamSpendTarget};
use octos_ui_protocol::ui_protocol::{RpcError, RpcRequest, TurnId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::AppState;
use super::router::AuthIdentity;
use super::team_auth::{TeamAction, TeamRuntime, team_err_to_rpc};
use super::team_scope::{authorize_session_workspace, is_team_session};
use crate::config::ConfiguredModelPrice;

pub const TEAM_SPEND_FEATURE: &str = "team.spend.v1";
pub const TEAM_SPEND_METHODS: &[&str] = &[
    "team/spend/limits/get",
    "team/spend/limits/set",
    "team/spend/usage/get",
    "team/spend/overrides/list",
    "team/spend/override/respond",
];

pub static TEAM_SPEND_DECISIONS: LazyLock<watch::Sender<()>> =
    LazyLock::new(|| watch::channel(()).0);
static SETTLED_RUNS: LazyLock<Mutex<VecDeque<String>>> = LazyLock::new(Mutex::default);

tokio::task_local! {
    /// Server-authoritative `(job_id, owner_profile_id)` for a scheduled cron fire.
    static CRON_JOB_CTX: (String, String);
}

pub async fn with_cron_job_context<T>(
    ctx: Option<(String, String)>,
    future: impl std::future::Future<Output = T>,
) -> T {
    match ctx {
        Some(pair) => CRON_JOB_CTX.scope(pair, future).await,
        None => future.await,
    }
}

fn current_cron_job_context() -> Option<(String, String)> {
    CRON_JOB_CTX.try_with(Clone::clone).ok()
}

pub fn is_method(method: &str) -> bool {
    TEAM_SPEND_METHODS.contains(&method)
}

fn mark_run_settled(run_id: &str) {
    if let Ok(mut q) = SETTLED_RUNS.lock()
        && !q.iter().any(|id| id == run_id)
    {
        if q.len() >= 512 {
            q.pop_front();
        }
        q.push_back(run_id.to_owned());
    }
}

fn take_run_settled(run_id: &str) -> bool {
    SETTLED_RUNS.lock().is_ok_and(|mut q| {
        q.iter()
            .position(|id| id == run_id)
            .and_then(|i| q.remove(i))
            .is_some()
    })
}

fn parse<T: for<'de> Deserialize<'de>>(value: &Value) -> Result<T, RpcError> {
    serde_json::from_value(value.clone())
        .map_err(|e| RpcError::invalid_params(format!("invalid params: {e}")))
}

fn json_ok<T: Serialize>(v: T) -> Result<Value, RpcError> {
    serde_json::to_value(v).map_err(|e| RpcError::internal_error(e.to_string()))
}

#[derive(Deserialize)]
struct LimitsSetParams {
    target: TeamSpendTarget,
    expected_revision: i64,
    #[serde(flatten)]
    patch: TeamSpendLimitPatch,
}

#[derive(Deserialize)]
struct OverrideRespondParams {
    override_id: String,
    decision: String,
    #[serde(default)]
    approved_max_microusd: Option<u64>,
}

fn map_spend_err(
    team: &TeamRuntime,
    actor: TeamActor<'_>,
    action: &str,
    target: Option<&str>,
    err: TeamAuthError,
) -> RpcError {
    let reason = match &err {
        TeamAuthError::NotOwner => Some("team_owner_required"),
        TeamAuthError::InvalidInput(m) if m.contains("team_spend_bound_unenforceable") => {
            Some("team_spend_bound_unenforceable")
        }
        _ => None,
    };
    if let Some(code) = reason {
        let _ = team
            .store()
            .record_denied_for_actor(actor, None, action, target, code);
        if code == "team_spend_bound_unenforceable" {
            return RpcError::permission_denied(err.to_string()).with_data(json!({ "kind": code }));
        }
    }
    team_err_to_rpc(err)
}

pub async fn rpc(
    state: &Arc<AppState>,
    enabled: bool,
    identity: Option<&AuthIdentity>,
    request: &RpcRequest<Value>,
) -> Result<Value, RpcError> {
    if !enabled {
        return Err(RpcError::method_not_supported(&request.method));
    }
    let Some(team) = state.team_workspaces.as_ref().map(Arc::clone) else {
        return Err(
            RpcError::permission_denied("team workspaces are not enabled")
                .with_data(json!({ "kind": "team_disabled" })),
        );
    };
    let (user, created_ms) = TeamRuntime::resolve_named_user(state, identity)?;
    let actor = TeamActor {
        user_id: &user.id,
        created_ms,
    };
    let (store, params) = (team.store(), &request.params);
    let err = |act, tgt, e| map_spend_err(&team, actor, act, tgt, e);
    match request.method.as_str() {
        "team/spend/limits/get" => {
            let target = params
                .get("target")
                .filter(|v| !v.is_null())
                .map(parse::<TeamSpendTarget>)
                .transpose()?;
            let view = store
                .get_spend_limits(actor, target.as_ref())
                .map_err(|e| err("spend.limits.get", None, e))?;
            json_ok(view)
        }
        "team/spend/limits/set" => {
            let p: LimitsSetParams = parse(params)?;
            let tkey = p.target.key();
            let policy = store
                .set_spend_limits(actor, &p.target, p.expected_revision, &p.patch)
                .map_err(|e| err("spend.limits.set", Some(&tkey), e))?;
            TEAM_SPEND_DECISIONS.send_replace(());
            json_ok(policy)
        }
        "team/spend/usage/get" => {
            let s = |k| params.get(k).and_then(Value::as_str);
            let sum = store
                .get_team_usage_summary(actor, s("workspace_id"), s("from_date"), s("to_date"))
                .map_err(|e| err("spend.usage.get", None, e))?;
            json_ok(sum)
        }
        "team/spend/overrides/list" => {
            let items = store
                .list_spend_overrides(actor, params.get("status").and_then(Value::as_str))
                .map_err(|e| err("spend.overrides.list", None, e))?;
            Ok(json!({ "overrides": items }))
        }
        "team/spend/override/respond" => {
            let p: OverrideRespondParams = parse(params)?;
            let (approve, action) = match p.decision.as_str() {
                "approve" => (true, "spend.override.approve"),
                "deny" => (false, "spend.override.deny"),
                _ => return Err(RpcError::invalid_params("decision must be approve or deny")),
            };
            let ovr = store
                .respond_spend_override(actor, &p.override_id, approve, p.approved_max_microusd)
                .map_err(|e| err(action, Some(&p.override_id), e))?;
            TEAM_SPEND_DECISIONS.send_replace(());
            json_ok(ovr)
        }
        _ => Err(RpcError::method_not_supported(&request.method)),
    }
}

#[derive(Serialize, Deserialize)]
struct TeamPricedAttempt {
    attempt_id: String,
    input_rate: Option<u64>,
    output_rate: Option<u64>,
    provider: String,
    model: String,
}

fn encode_attempt(
    id: String,
    ir: Option<u64>,
    or: Option<u64>,
    provider: String,
    model: String,
) -> Result<String> {
    Ok(serde_json::to_string(&TeamPricedAttempt {
        attempt_id: id,
        input_rate: ir,
        output_rate: or,
        provider,
        model,
    })?)
}

impl TeamPricedAttempt {
    fn cost(&self, input: u64, output: u64) -> Option<u64> {
        let (ir, or) = (self.input_rate?, self.output_rate?);
        (u128::from(input) * u128::from(ir) + u128::from(output) * u128::from(or))
            .div_ceil(1_000_000)
            .try_into()
            .ok()
    }
}

fn price_rate(p: f64) -> Option<u64> {
    let u = (p * 1_000_000.0).round();
    (u.is_finite() && (0.0..=((1u64 << 53) - 1) as f64).contains(&u) && u / 1_000_000.0 == p)
        .then_some(u as u64)
}

fn estimate_bound(
    prices: &HashMap<String, ConfiguredModelPrice>,
    model: &str,
    req: &mut serde_json::Map<String, Value>,
) -> Result<(Option<u64>, Option<u64>, Option<u64>)> {
    let rates = prices.get(model).and_then(ConfiguredModelPrice::rates);
    let Some((ir, or)) =
        rates.and_then(|r| price_rate(r.input_per_million).zip(price_rate(r.output_per_million)))
    else {
        return Ok((None, None, None));
    };
    let max_out = req
        .get("max_completion_tokens")
        .or_else(|| req.get("max_tokens"))
        .and_then(Value::as_u64);
    let non_text = req
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|ms| {
            ms.iter()
                .filter_map(|m| m["content"].as_array())
                .flatten()
                .any(|p| p["type"] != "text")
        });
    req.retain(|k, _| {
        matches!(
            k.as_str(),
            "messages" | "tools" | "tool_choice" | "response_format"
        )
    });
    let inp = u64::try_from(serde_json::to_vec(req)?.len()).unwrap_or(u64::MAX);
    let bound = (!non_text).then_some(max_out).flatten().and_then(|mo| {
        (u128::from(inp) * u128::from(ir) + u128::from(mo) * u128::from(or))
            .div_ceil(1_000_000)
            .try_into()
            .ok()
    });
    Ok((Some(ir), Some(or), bound))
}

struct DropGuard {
    team: Arc<TeamRuntime>,
    attempt_id: Option<String>,
    run_id: Option<String>,
}

impl DropGuard {
    fn disarm(slot: &mut Option<Self>) {
        if let Some(g) = slot.as_mut() {
            g.attempt_id = None;
        }
    }
}

impl Drop for DropGuard {
    fn drop(&mut self) {
        let Some(id) = self.attempt_id.take() else {
            return;
        };
        let (team, run_id) = (Arc::clone(&self.team), self.run_id.take());
        tokio::task::spawn_blocking(move || {
            if let Some(rid) = run_id {
                let _ = team.store().settle_team_attempt(&TeamAttemptSettlement {
                    attempt_id: &id,
                    run_id: &rid,
                    actual_microusd: 0,
                    input_tokens: 0,
                    output_tokens: 0,
                    record_usage: false,
                });
            } else {
                let _ = team.store().cancel_attempt_override(&id);
            }
        });
    }
}

struct TurnMeta {
    team: Arc<TeamRuntime>,
    member_id: String,
    user_id: String,
    workspace_id: String,
    session_id: String,
    run_id: String,
    job_id: Option<String>,
    origin_kind: String,
}

struct DeniedTeamSpend {
    reason: &'static str,
}

#[async_trait::async_trait]
impl OpenAiBilling for DeniedTeamSpend {
    fn is_team_billing(&self) -> bool {
        true
    }

    async fn reserve(&self, _endpoint: &reqwest::Url, _body: &[u8]) -> Result<String> {
        eyre::bail!("{}", self.reason);
    }

    async fn settle(&self, _attempt: &str, _usage: &Value) -> Result<()> {
        Ok(())
    }
}

pub struct TeamTurnSpend {
    meta: Arc<TurnMeta>,
    prices: HashMap<String, ConfiguredModelPrice>,
    denied: AtomicBool,
}

fn user_identity_for_profile(state: &AppState, profile_id: &str) -> Option<AuthIdentity> {
    let user = state.user_store.as_ref()?.get(profile_id).ok()??;
    Some(AuthIdentity::User {
        id: user.id,
        role: user.role,
        account_created_at: Some(user.created_at),
    })
}

fn resolve_actor_identity(
    state: &AppState,
    identity: Option<&AuthIdentity>,
    profile_hint: &str,
) -> Option<(AuthIdentity, &'static str, Option<String>)> {
    if let Some((job_id, owner_profile)) = current_cron_job_context() {
        let id = user_identity_for_profile(state, &owner_profile)?;
        return Some((id, "scheduled", Some(job_id)));
    }
    if let Some(id) = identity {
        return Some((id.clone(), "interactive", None));
    }
    let id = user_identity_for_profile(state, profile_hint)?;
    Some((id, "scheduled", None))
}

pub fn for_interactive_turn(
    state: &Arc<AppState>,
    identity: Option<&AuthIdentity>,
    profile_hint: &str,
    session: &SessionKey,
    turn: &TurnId,
    prices: HashMap<String, ConfiguredModelPrice>,
) -> Option<Arc<dyn OpenAiBilling>> {
    let cron_ctx = current_cron_job_context();
    let effective_profile = cron_ctx
        .as_ref()
        .map(|(_, p)| p.as_str())
        .unwrap_or(profile_hint);
    let team_session = is_team_session(state, identity, Some(effective_profile), session);
    let Some(team) = state.team_workspaces.as_ref().map(Arc::clone) else {
        return team_session.then(|| {
            Arc::new(DeniedTeamSpend {
                reason: "Team workspaces are disabled for this session",
            }) as Arc<dyn OpenAiBilling>
        });
    };
    let Some((resolved, origin_kind, job_id)) =
        resolve_actor_identity(state, identity, effective_profile)
    else {
        return team_session.then(|| {
            Arc::new(DeniedTeamSpend {
                reason: "Team spend billing requires an authenticated member identity",
            }) as Arc<dyn OpenAiBilling>
        });
    };
    let action = if job_id.is_some() {
        TeamAction::Schedule
    } else {
        TeamAction::Run
    };
    let grant = match authorize_session_workspace(
        state,
        Some(&resolved),
        Some(effective_profile),
        session,
        action,
    ) {
        Ok(Some(g)) => g,
        Ok(None) => return None,
        Err(_) => {
            return Some(Arc::new(DeniedTeamSpend {
                reason: "Team workspace authorization denied for this turn",
            }));
        }
    };
    let AuthIdentity::User { id: user_id, .. } = resolved else {
        return Some(Arc::new(DeniedTeamSpend {
            reason: "Team spend billing requires a named user identity",
        }));
    };
    Some(Arc::new(TeamTurnSpend {
        meta: Arc::new(TurnMeta {
            team,
            member_id: grant.membership_id,
            user_id,
            workspace_id: grant.workspace_id,
            session_id: session.0.clone(),
            run_id: turn.0.to_string(),
            job_id,
            origin_kind: origin_kind.to_owned(),
        }),
        prices,
        denied: AtomicBool::new(false),
    }))
}

#[async_trait::async_trait]
impl OpenAiBilling for TeamTurnSpend {
    fn origin(&self) -> Option<(&str, &str)> {
        Some((&self.meta.user_id, &self.meta.session_id))
    }

    fn is_team_billing(&self) -> bool {
        true
    }

    async fn reserve(&self, endpoint: &reqwest::Url, body: &[u8]) -> Result<String> {
        ensure!(
            !self.denied.load(Ordering::Acquire),
            "Team spending denied for this turn"
        );
        let mut request: serde_json::Map<String, Value> = serde_json::from_slice(body)?;
        let model = request
            .get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("Missing request model"))?
            .to_string();
        let provider = request
            .get("provider")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("openai")
            .to_string();
        let attempt_id = uuid::Uuid::new_v4().to_string();
        let (input_rate, output_rate, maximum) =
            estimate_bound(&self.prices, &model, &mut request)?;
        let route = endpoint.origin().ascii_serialization();
        let mut decisions = TEAM_SPEND_DECISIONS.subscribe();
        let mut pending: Option<DropGuard> = None;
        loop {
            let (meta, aid, p, m, r) = (
                Arc::clone(&self.meta),
                attempt_id.clone(),
                provider.clone(),
                model.clone(),
                route.clone(),
            );
            let (admission, mut unsent) = tokio::task::spawn_blocking(move || {
                let adm = meta.team.store().admit_team_attempt(&TeamAttemptRequest {
                    attempt_id: &aid,
                    charged_member_id: &meta.member_id,
                    charged_user_id: &meta.user_id,
                    workspace_id: &meta.workspace_id,
                    session_id: &meta.session_id,
                    job_id: meta.job_id.as_deref(),
                    origin_kind: &meta.origin_kind,
                    provider: Some(&p),
                    model: &m,
                    route: &r,
                    maximum_microusd: maximum,
                })?;
                let unsent =
                    matches!(adm, TeamSpendAdmission::Reserved { .. }).then(|| DropGuard {
                        team: Arc::clone(&meta.team),
                        attempt_id: Some(aid),
                        run_id: Some(meta.run_id.clone()),
                    });
                Ok::<_, eyre::Report>((adm, unsent))
            })
            .await??;
            match admission {
                TeamSpendAdmission::Reserved { .. } => {
                    DropGuard::disarm(&mut pending);
                    DropGuard::disarm(&mut unsent);
                    return encode_attempt(attempt_id, input_rate, output_rate, provider, model);
                }
                TeamSpendAdmission::UnboundedAllowed => {
                    DropGuard::disarm(&mut pending);
                    return encode_attempt(attempt_id, None, None, provider, model);
                }
                TeamSpendAdmission::Denied => {
                    DropGuard::disarm(&mut pending);
                    self.denied.store(true, Ordering::Release);
                    eyre::bail!("Team spending denied for this turn");
                }
                TeamSpendAdmission::AlreadyRecorded => eyre::bail!("Team spend already dispatched"),
                TeamSpendAdmission::Pending(_) => {
                    pending.get_or_insert_with(|| DropGuard {
                        team: Arc::clone(&self.meta.team),
                        attempt_id: Some(attempt_id.clone()),
                        run_id: None,
                    });
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(3),
                        decisions.changed(),
                    )
                    .await;
                }
            }
        }
    }

    async fn settle(&self, attempt: &str, usage: &Value) -> Result<()> {
        let (Some(input), Some(output)) = (
            usage["prompt_tokens"].as_u64(),
            usage["completion_tokens"].as_u64(),
        ) else {
            return Ok(());
        };
        let parsed: TeamPricedAttempt = serde_json::from_str(attempt)?;
        let meta = Arc::clone(&self.meta);
        tokio::task::spawn_blocking(move || {
            if let Some(actual) = parsed.cost(input, output) {
                meta.team
                    .store()
                    .settle_team_attempt(&TeamAttemptSettlement {
                        attempt_id: &parsed.attempt_id,
                        run_id: &meta.run_id,
                        actual_microusd: actual,
                        input_tokens: input,
                        output_tokens: output,
                        record_usage: true,
                    })?;
            } else {
                meta.team.store().record_team_usage(&TeamUsageInput {
                    workspace_id: &meta.workspace_id,
                    session_id: &meta.session_id,
                    run_id: &meta.run_id,
                    attempt_id: Some(&parsed.attempt_id),
                    charged_member_id: Some(&meta.member_id),
                    charged_user_id: Some(&meta.user_id),
                    job_id: meta.job_id.as_deref(),
                    origin_kind: &meta.origin_kind,
                    provider: Some(&parsed.provider),
                    model: Some(&parsed.model),
                    input_tokens: input,
                    output_tokens: output,
                    cost_microusd: None,
                })?;
            }
            mark_run_settled(&meta.run_id);
            Ok::<_, eyre::Report>(())
        })
        .await?
    }
}

pub fn record_completed_run_if_team(
    state: &Arc<AppState>,
    identity: Option<&AuthIdentity>,
    profile_hint: &str,
    session: &SessionKey,
    run_id: &str,
    provider: Option<&str>,
    model: Option<&str>,
    input_tokens: u64,
    output_tokens: u64,
    estimated_cost_usd: Option<f64>,
) {
    if take_run_settled(run_id) {
        return;
    }
    let Some(team) = state.team_workspaces.as_ref().map(Arc::clone) else {
        return;
    };
    let Some((resolved, origin_kind, job_id)) =
        resolve_actor_identity(state, identity, profile_hint)
    else {
        return;
    };
    let Ok(Some(grant)) = authorize_session_workspace(
        state,
        Some(&resolved),
        Some(profile_hint),
        session,
        TeamAction::Read,
    ) else {
        return;
    };
    let user_id = match resolved {
        AuthIdentity::User { id, .. } => Some(id),
        _ => None,
    };
    let cost_microusd = estimated_cost_usd
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| (v * 1_000_000.0).round() as u64);
    let (sid, rid, prov, mdl) = (
        session.0.clone(),
        run_id.to_owned(),
        provider.map(str::to_owned),
        model.map(str::to_owned),
    );
    tokio::task::spawn_blocking(move || {
        let _ = team.store().record_team_usage(&TeamUsageInput {
            workspace_id: &grant.workspace_id,
            session_id: &sid,
            run_id: &rid,
            attempt_id: Some(&format!("run:{rid}")),
            charged_member_id: Some(&grant.membership_id),
            charged_user_id: user_id.as_deref(),
            job_id: job_id.as_deref(),
            origin_kind,
            provider: prov.as_deref(),
            model: mdl.as_deref(),
            input_tokens,
            output_tokens,
            cost_microusd,
        });
    });
}
