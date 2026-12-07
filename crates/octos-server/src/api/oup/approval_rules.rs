use super::super::*;
use crate::runtime::resource_rules::WorkspaceRules;
use octos_core::resource_rules::{Decision, Operation, ResourceRule, Selector};
use octos_store::resource_rules::{Change, Conflict, Source};
use octos_ui_protocol::resource_rules as wire;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub(in super::super) fn is_method(method: &str) -> bool {
    wire::METHODS.contains(&method) || matches!(method, wire::GET_MODE | wire::SET_MODE)
}

type Result<T> = std::result::Result<T, RpcError>;

fn reason(kind: &str, message: &str) -> RpcError {
    let error = if kind == "permission_denied" {
        RpcError::permission_denied(message)
    } else {
        RpcError::invalid_params(message)
    };
    error.with_data(json!({"reason":kind}))
}
fn denied() -> RpcError {
    reason(
        "permission_denied",
        "Workspace approval settings are unavailable",
    )
}
fn storage(e: impl std::fmt::Display) -> RpcError {
    tracing::warn!(error=%e,"workspace approval settings unavailable");
    RpcError::internal_error("Workspace approval storage is unavailable")
}
fn stale() -> RpcError {
    reason(
        "revision_conflict",
        "Workspace policy changed. Refresh before saving.",
    )
}
fn expired() -> RpcError {
    reason("preview_expired", "Preview the change again")
}
fn rejected(error: Conflict) -> RpcError {
    match error {
        Conflict::Unmanaged => denied(),
        Conflict::Revision | Conflict::RuleMissing => stale(),
        Conflict::IdempotencyKey => {
            reason("idempotency_conflict", "This request ID was already used")
        }
    }
}

pub(in super::super) struct Ticket {
    token: Uuid,
    created: Instant,
    owner: String,
    key: String,
    session: SessionKey,
    revision: u64,
    change: Change,
}

struct Workspace {
    ledger: Arc<UiProtocolLedger>,
    root: PathBuf,
    settings: WorkspaceRules,
    owner: String,
    label: String,
    id: String,
}

impl Workspace {
    fn open(
        ws: &WsConnection,
        state: &AppState,
        scope: Option<&str>,
        session: &SessionKey,
        reference: Option<&str>,
    ) -> Result<Self> {
        let opened = ws
            .resolve_open_store(state, scope, session, reference)?
            .ok_or_else(denied)?;
        Self::bound(ws, state, scope, &opened)
    }

    fn bound(
        ws: &WsConnection,
        state: &AppState,
        scope: Option<&str>,
        opened: &OpenedStore,
    ) -> Result<Self> {
        let identity = ws
            .notification_identity
            .as_ref()
            .filter(|_| ws.server_owns_turns() && cfg!(unix))
            .ok_or_else(denied)?;
        let profile = &opened.profile;
        let generation =
            notification_rpc::check_owner(state, identity, scope, profile).map_err(|_| denied())?;
        if let AuthIdentity::User {
            account_created_at, ..
        } = identity
            && *account_created_at != generation
        {
            return Err(denied());
        }
        let root = opened.workspace.as_ref().ok_or_else(denied)?.root.clone();
        let row = crate::api::workspace_registry::resolve_session_ref(
            state,
            Some(profile),
            opened.reference.as_deref().ok_or_else(denied)?,
        )?;
        let workspace = row
            .workspace
            .filter(|w| w.available && !w.archived && Path::new(&w.canonical_path) == root)
            .ok_or_else(denied)?;
        let profiles = state.profile_store.as_ref().ok_or_else(denied)?;
        let config = profiles.get(profile).map_err(storage)?.ok_or_else(denied)?;
        let owner =
            crate::api::notification_events::owner_key_for_account(state, profile, generation)
                .map_err(storage)?;
        let settings = WorkspaceRules::bind(&profiles.resolve_data_dir(&config), &owner, &root)
            .map_err(storage)?;
        Ok(Self {
            ledger: Arc::clone(&opened.ledger),
            root,
            settings,
            owner,
            label: workspace.display_name,
            id: workspace.workspace_id,
        })
    }

    fn check(&self, id: &str) -> Result<()> {
        if self.id != id { Err(denied()) } else { Ok(()) }
    }
}

fn parse<T: serde::de::DeserializeOwned>(request: &RpcRequest<Value>) -> Result<T> {
    serde_json::from_value(request.params.clone())
        .map_err(|_| RpcError::invalid_params("Invalid workspace approval request"))
}

pub(in super::super) async fn dispatch(
    ws: &WsConnection,
    state: &Arc<AppState>,
    scope: Option<&str>,
    request: &RpcRequest<Value>,
) -> Result<Value> {
    let ctx: wire::List = parse(request)?;
    let w = Workspace::open(
        ws,
        state,
        scope,
        &ctx.session_id,
        ctx.session_ref.as_deref(),
    )?;
    if let Some(id) = ctx.workspace_id.as_deref() {
        w.check(id)?
    }
    let policy = w.settings.policy().map_err(storage)?;
    let revision = policy.revision.to_string();
    if request.method == wire::GET_MODE {
        return Ok(json!({"workspace_id":w.id,"revision":revision,"enabled":policy.managed}));
    }
    if request.method == wire::SET_MODE {
        let p: wire::SetMode = parse(request)?;
        w.check(&p.workspace_id)?;
        if p.expected_revision != revision {
            return Err(stale());
        }
        let db = w.settings.activate_database().map_err(storage)?;
        let next = db
            .set_workspace_mode(&w.settings.key, &w.root, policy.revision, p.enabled)
            .map_err(storage)?
            .map_err(rejected)?;
        return Ok(json!({"workspace_id":w.id,"revision":next.to_string(),"enabled":p.enabled}));
    }
    if !policy.managed {
        return Err(denied());
    }
    let permissions = effective_permissions_for_session(state, &ctx.session_id, scope).await?;
    if request.method == wire::LIST {
        if ctx.revision.as_ref().is_some_and(|v| v != &revision)
            || (ctx.cursor.is_some() && (ctx.revision.is_none() || ctx.workspace_id.is_none()))
        {
            return Err(stale());
        }
        let offset = ctx
            .cursor
            .map(|c| c.parse::<usize>().map_err(|_| stale()))
            .transpose()?
            .unwrap_or(0);
        if offset > policy.rules.len() {
            return Err(stale());
        }
        let mut rules = Vec::new();
        for (id, entry) in policy.rules.iter().skip(offset).take(64) {
            let r = &entry.rule;
            let condition = unavailable(r, &permissions);
            let shadows: Vec<_> = policy
                .overlaps(r, Some(*id))
                .filter(|(_, other)| other.rule.decision > r.decision)
                .collect();
            let covered = shadows
                .iter()
                .any(|(_, other)| other.rule.selector.contains(&r.selector));
            let explanation = match condition {
                Some(message) => message.to_owned(),
                None if shadows.is_empty() => String::new(),
                None => format!(
                    "{} by {}",
                    if covered {
                        "Shadowed"
                    } else {
                        "Partly shadowed"
                    },
                    shadows
                        .iter()
                        .map(|(id, _)| id.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            };
            rules.push(json!({"id":id,"revision":entry.revision.to_string(),"operation":r.operation,"decision":r.decision,
              "selector":display_selector(&r.selector),"summary":summary(r),"source":match entry.source {Source::Settings=>"Workspace owner",Source::Approval(_)=>"Approval"},
              "effective":condition.is_none() && !covered,"reason":explanation}));
        }
        let next = offset + rules.len();
        return Ok(
            json!({"workspace_id":w.id,"workspace_label":w.label,"revision":revision,"permission_mode":permissions.permission_profile,
           "can_manage":true,"rules":rules,"next_cursor":(next<policy.rules.len()).then(||next.to_string())}),
        );
    }
    if request.method == wire::APPLY {
        let p: wire::Apply = parse(request)?;
        let c = p.commit;
        let expected = c.expected_revision.parse().map_err(|_| stale())?;
        if c.idempotency_key.is_empty() || c.idempotency_key.len() > 256 {
            return Err(RpcError::invalid_params("Invalid idempotency key"));
        }
        let store = w.settings.database().map_err(storage)?;
        let applied = match store
            .applied(
                &w.settings.key,
                &c.idempotency_key,
                expected,
                c.preview_token,
            )
            .map_err(storage)?
        {
            Some(result) => result.map_err(rejected)?,
            None => {
                let tickets = ws.rule_previews.lock().map_err(storage)?;
                let t = tickets
                    .iter()
                    .find(|t| {
                        t.token == c.preview_token
                            && t.created.elapsed() < Duration::from_secs(300)
                            && t.owner == w.owner
                            && t.key == w.settings.key
                            && t.session == ctx.session_id
                    })
                    .ok_or_else(expired)?;
                if t.revision != expected || expected != policy.revision {
                    return Err(stale());
                }
                if let Change::Create(r, _) | Change::Update(_, r) = &t.change
                    && unavailable(r, &permissions).is_some()
                {
                    return Err(denied());
                }
                if matches!(t.change, Change::Create(_, Source::Approval(_))) {
                    return Err(denied());
                }
                let change = t.change.clone();
                drop(tickets);
                store
                    .apply(
                        &w.settings.key,
                        &c.idempotency_key,
                        expected,
                        c.preview_token,
                        change,
                    )
                    .map_err(storage)?
                    .map_err(rejected)?
            }
        };
        if applied.approved_request.is_some() {
            return Err(denied());
        }
        return Ok(receipt(&w, &c, &applied));
    }
    let p: wire::Preview = parse(request)?;
    if p.expected_revision != revision {
        return Err(stale());
    }
    let (change, replace) = match p.intent {
        wire::Intent::Create { rule } => (Change::Create(normalize(rule)?, Source::Settings), None),
        wire::Intent::Update { rule_id, rule } if policy.rules.contains_key(&rule_id) => {
            (Change::Update(rule_id, normalize(rule)?), Some(rule_id))
        }
        wire::Intent::Delete { rule_id } if policy.rules.contains_key(&rule_id) => {
            (Change::Delete(rule_id), Some(rule_id))
        }
        wire::Intent::Approval {
            approval_id,
            scope_id,
        } if scope_id == card::EXACT => {
            let rule = state
                .server_runtime()
                .contracts
                .approvals
                .pending_rule(&ctx.session_id, &ApprovalId(approval_id), &w.settings.key)
                .ok_or_else(|| {
                    reason(
                        "not_eligible",
                        "This approval has no pending rule for the opened workspace",
                    )
                })?;
            (Change::Create(rule, Source::Approval(approval_id)), None)
        }
        _ => return Err(stale()),
    };
    let removing = matches!(change, Change::Delete(_));
    let rule = match &change {
        Change::Create(r, _) | Change::Update(_, r) => r,
        Change::Delete(id) => &policy.rules[id].rule,
    };
    let overlaps = policy.overlaps(rule, replace).collect::<Vec<_>>();
    let shadowed = overlaps
        .iter()
        .filter(|(_, entry)| entry.rule.decision > rule.decision)
        .map(|(id, _)| id)
        .collect::<Vec<_>>();
    let condition = (!removing)
        .then(|| unavailable(rule, &permissions))
        .flatten();
    let token = condition.is_none().then(Uuid::new_v4);
    let before = replace
        .and_then(|id| policy.rules.get(&id))
        .map(|e| summary(&e.rule))
        .unwrap_or_else(|| "Existing workspace policy".into());
    let after = if removing {
        "Use remaining workspace policy".into()
    } else {
        summary(rule)
    };
    let result = json!({"workspace_id":w.id, "revision":revision,"before":before,"after":after,"summary":after,
        "overlaps":overlaps.iter().map(|(id,_)|id).collect::<Vec<_>>(),"shadowed_by":shadowed,"conditions":condition.into_iter().collect::<Vec<_>>(),"can_apply":token.is_some(),"preview_token":token});
    if let Some(token) = token {
        let mut tickets = ws.rule_previews.lock().map_err(storage)?;
        tickets.retain(|t| t.created.elapsed() < Duration::from_secs(300));
        if tickets.len() >= 64 {
            tickets.remove(0);
        }
        tickets.push(Ticket {
            token,
            created: Instant::now(),
            owner: w.owner,
            key: w.settings.key,
            session: ctx.session_id,
            revision: policy.revision,
            change,
        });
    }
    Ok(result)
}

fn unavailable(r: &ResourceRule, p: &octos_agent::EffectivePermissions) -> Option<&'static str> {
    if r.decision == Decision::Allow
        && matches!(r.selector, Selector::Path { .. })
        && matches!(r.operation, Operation::Write | Operation::Delete)
        && !p.file_access.allows_write()
    {
        return Some("Current permission mode is read-only");
    }
    if matches!(
        (&r.selector, r.operation),
        (Selector::Domain { .. }, Operation::Write) | (Selector::Path { .. }, Operation::Delete)
    ) {
        return Some("No managed tool supports this operation");
    }
    // N180: the argv-whitelist executor ships only on unix; other platforms
    // keep the honest "no executor" condition instead of saving a rule that
    // can never run.
    if matches!(r.selector, Selector::Command { .. }) && !cfg!(unix) {
        return Some("This workspace has no registered bounded command executor");
    }
    None
}

#[path = "approval_rules/selectors.rs"]
mod selectors;
use selectors::{display_selector, normalize, summary};

#[path = "approval_rules/card.rs"]
mod card;
pub(in super::super) use card::{request_card, respond};

fn receipt(
    w: &Workspace,
    c: &wire::Commit,
    applied: &octos_store::resource_rules::Applied,
) -> Value {
    json!({"workspace_id":w.id,"revision":applied.revision.to_string(),"rule_id":applied.rule_id,"action":applied.action,"idempotency_key":c.idempotency_key})
}

pub(in super::super) fn advertise(
    ws: &WsConnection,
    state: &AppState,
    scope: Option<&str>,
    opened: &OpenedStore,
    caps: &mut UiProtocolCapabilities,
) {
    if let Ok(w) = Workspace::bound(ws, state, scope, opened) {
        caps.supported_methods
            .extend([wire::GET_MODE.to_owned(), wire::SET_MODE.to_owned()]);
        if w.settings.policy().is_ok_and(|p| p.managed) {
            caps.supported_features.push(wire::FEATURE.into());
            caps.supported_methods
                .extend(wire::METHODS.map(str::to_string));
        }
    }
}
