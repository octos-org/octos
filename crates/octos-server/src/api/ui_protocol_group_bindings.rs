use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use octos_bus::im_group_message::GroupMessage;
use octos_store::im_group_bindings as store;
use octos_ui_protocol::im_group_bindings as wire;
use octos_ui_protocol::ui_protocol::rpc_error_codes;

use super::super::{notification_events::owner_key_for_account, workspace_registry};
use super::*;

const PAGE_SIZE: usize = 8;

#[derive(Deserialize)]
struct Params {
    session_ref: String,
    cursor: Option<String>,
    idempotency_key: Option<String>,
    destination_id: Option<String>,
    pairing_id: Option<uuid::Uuid>,
    binding_id: Option<uuid::Uuid>,
    expected_revision: Option<String>,
    members: Option<Vec<wire::Member>>,
}

pub(super) async fn dispatch(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &UiProtocolLedger,
    profile_scope: Option<&str>,
    request: &RpcRequest<Value>,
) -> Result<Value, RpcError> {
    let Some(identity) = ws
        .notification_identity
        .as_ref()
        .filter(|_| !ws.is_external())
    else {
        return Err(RpcError::method_not_supported(&request.method));
    };
    let p: Params = serde_json::from_value(request.params.clone()).map_err(|_| invalid())?;
    if p.session_ref.is_empty() || p.session_ref.len() > 256 {
        return Err(invalid());
    }
    let record = workspace_registry::resolve_session_ref(state, profile_scope, &p.session_ref)
        .map_err(|_| not_found())?;
    let profile = &record.profile_id;
    let generation =
        notification_rpc::check_owner_generation(state, identity, profile_scope, profile)
            .map_err(|_| not_found())?;
    let data_dir = super::super::handlers::resolve_profile_data_dir_by_id(state, profile)
        .map_err(|_| not_found())?;
    let workspace = record
        .workspace
        .filter(|workspace| workspace.available && !workspace.archived)
        .ok_or_else(not_found)?;
    workspace_registry::notification_session(state, &data_dir, profile, &p.session_ref)
        .ok_or_else(not_found)?;
    let workspace_path = PathBuf::from(&workspace.canonical_path);
    let workspace = store::Workspace {
        owner: owner_key_for_account(state, profile, generation).map_err(storage)?,
        profile: profile.clone(),
        workspace_id: workspace.workspace_id,
    };
    let targets = ledger.notifications.targets(profile, &workspace.owner);
    let bindings = ledger.group_bindings().await.map_err(storage)?;
    let now = Utc::now();
    if request.method == wire::LIST {
        let view = bindings.list(&workspace, now).map_err(storage)?;
        let offset = p
            .cursor
            .map(|cursor| read_cursor(&workspace, view.revision, &cursor))
            .transpose()?
            .unwrap_or(0);
        if offset > view.bindings.len() {
            return Err(invalid());
        }
        let next = offset + PAGE_SIZE;
        let next_cursor = (next < view.bindings.len())
            .then(|| serde_json::to_vec(&(&workspace, view.revision, next)))
            .transpose()
            .map_err(|error| storage(error.into()))?
            .map(|cursor| URL_SAFE_NO_PAD.encode(cursor));
        return Ok(json!(wire::List {
            revision: revision(view.revision),
            bindings: view
                .bindings
                .into_iter()
                .skip(offset)
                .take(PAGE_SIZE)
                .map(|binding| binding_view(binding, &targets))
                .collect(),
            pairings: view.pairings.into_iter().map(pairing_view).collect(),
            destinations: targets
                .iter()
                .filter(|target| target.recipient.group_installation().is_some())
                .map(|target| target.info.clone())
                .collect(),
            next_cursor,
        }));
    }
    let request_id = p
        .idempotency_key
        .as_deref()
        .filter(|id| !id.is_empty() && id.len() <= 256)
        .ok_or_else(invalid)?;
    if let Some(team) = state.team_workspaces.as_ref()
        && let Some(team_ws_id) = team.store().workspace_for_path(&workspace_path)
    {
        team.authorize_workspace(
            state,
            Some(identity),
            &team_ws_id,
            crate::api::team_auth::TeamAction::Write,
        )?;
    }
    let _admission = ledger.group_admission.lock().await;
    let mutation = match request.method.as_str() {
        wire::PAIR => {
            let id = p.destination_id.as_deref().ok_or_else(invalid)?;
            if let Some(store::AppliedChange::Pairing(pairing)) = bindings
                .repeated_pairing(&workspace, request_id, id)
                .map_err(storage)?
                .map_err(rejected)?
            {
                return Ok(json!(pairing_view(pairing)));
            }
            store::Mutation::Pair(
                live_destination(&targets, id).ok_or_else(destination_unavailable)?,
            )
        }
        wire::SET => {
            let target = match (p.pairing_id, p.binding_id) {
                (Some(id), None) => store::Target::Pairing(id),
                (None, Some(id)) => store::Target::Binding(id),
                _ => return Err(invalid()),
            };
            let expected_revision = parse_revision(p.expected_revision)?;
            let members_in = p
                .members
                .filter(|members| members.len() <= 64)
                .ok_or_else(invalid)?;
            let count = members_in.len();
            let mut members = BTreeMap::new();
            let mut member_users = BTreeMap::new();
            for m in members_in {
                if let Some(user_id) = m.member_user_id {
                    if user_id.is_empty() || user_id.len() > 256 || user_id.trim() != user_id {
                        return Err(invalid());
                    }
                    member_users.insert(m.sender_id.clone(), user_id);
                }
                members.insert(m.sender_id, m.role);
            }
            if members.len() != count {
                return Err(invalid());
            }
            let (destination, recorded) = bindings
                .set_destination(&workspace, request_id, &target)
                .map_err(storage)?
                .map_err(rejected)?;
            if !recorded
                && live_destination(&targets, &destination.id).as_ref() != Some(&destination)
            {
                return Err(destination_unavailable());
            }
            store::Mutation::Set {
                target,
                destination,
                expected_revision,
                members,
                member_users,
            }
        }
        wire::REVOKE => store::Mutation::Revoke {
            binding_id: p.binding_id.ok_or_else(invalid)?,
            expected_revision: parse_revision(p.expected_revision)?,
        },
        _ => return Err(RpcError::method_not_supported(&request.method)),
    };
    let change = bindings
        .mutate(&workspace, request_id, mutation, now)
        .map_err(storage)?
        .map_err(rejected)?;
    Ok(match change {
        store::AppliedChange::Pairing(pairing) => json!(pairing_view(pairing)),
        store::AppliedChange::Binding(binding) => json!(binding_view(binding, &targets)),
        store::AppliedChange::Revoked {
            id,
            revision: generation,
        } => {
            json!({"binding_id": id, "revision": revision(generation), "revoked": true})
        }
    })
}

pub(super) async fn handle_pairing(
    ledger: &UiProtocolLedger,
    installation: store::Installation,
    message: GroupMessage,
) -> eyre::Result<()> {
    let Some(challenge) = message
        .text
        .strip_prefix("/octos-pair ")
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
    else {
        return Ok(());
    };
    let group = store::Group {
        installation,
        id: message.group_id,
    };
    let label = message.group_label.unwrap_or_else(|| group.id.clone());
    ledger.group_bindings().await?.prove(
        challenge,
        &store::Message {
            group: &group,
            id: &message.message_id,
            sender_id: &message.sender_id,
            sent_at: message.sent_at,
        },
        label,
        Utc::now(),
    )?;
    Ok(())
}

fn live_destination(
    targets: &[Arc<super::super::notification_events::DestinationBinding>],
    id: &str,
) -> Option<store::Destination> {
    let target = targets.iter().find(|target| target.info.id == id)?;
    let (installation, sender_id) = target.recipient.group_installation()?;
    Some(store::Destination {
        id: target.info.id.clone(),
        installation,
        sender_id,
    })
}

fn binding_view(
    binding: store::Binding,
    targets: &[Arc<super::super::notification_events::DestinationBinding>],
) -> wire::Binding {
    wire::Binding {
        binding_id: binding.id,
        revision: revision(binding.revision),
        group: group_view(binding.group),
        destination_label: targets
            .iter()
            .find(|target| target.info.id == binding.destination.id)
            .map(|target| target.info.label.clone()),
        destination_id: binding.destination.id,
        members: binding
            .members
            .into_iter()
            .map(|(sender_id, role)| {
                let member_user_id = binding.member_users.get(&sender_id).cloned();
                wire::Member {
                    sender_id,
                    role,
                    member_user_id,
                }
            })
            .collect(),
    }
}

fn pairing_view(pairing: store::Pairing) -> wire::Pairing {
    wire::Pairing {
        pairing_id: pairing.id,
        challenge: pairing.challenge,
        expires_at: pairing.expires_at,
        destination_id: pairing.destination.id,
        group: pairing.verified.map(group_view),
    }
}

fn group_view(group: store::VerifiedGroup) -> wire::Group {
    wire::Group {
        platform: group.group.installation.platform,
        group_id: group.group.id,
        label: group.label,
    }
}

fn revision(generation: u64) -> String {
    format!("r{generation}")
}

fn parse_revision(raw: Option<String>) -> Result<u64, RpcError> {
    raw.as_deref()
        .and_then(|value| value.strip_prefix('r'))
        .and_then(|value| value.parse().ok())
        .ok_or_else(invalid)
}

fn read_cursor(
    workspace: &store::Workspace,
    revision: u64,
    cursor: &str,
) -> Result<usize, RpcError> {
    if cursor.len() > 2048 {
        return Err(invalid());
    }
    let bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid())?;
    let (scope, at, offset): (store::Workspace, u64, usize) =
        serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if scope != *workspace || offset == 0 || offset % PAGE_SIZE != 0 {
        return Err(invalid());
    }
    if at != revision {
        return Err(rejected(store::Rejection::Conflict));
    }
    Ok(offset)
}

fn invalid() -> RpcError {
    RpcError::invalid_params("Invalid workspace group binding request")
}

fn not_found() -> RpcError {
    RpcError::new(
        rpc_error_codes::RESOURCE_NOT_FOUND,
        "Workspace group binding resource not found",
    )
}

fn destination_unavailable() -> RpcError {
    RpcError::new(
        rpc_error_codes::RESOURCE_CONFLICT,
        "Private destination unavailable",
    )
    .with_data(json!({"kind": "destination_unavailable"}))
}

fn rejected(rejection: store::Rejection) -> RpcError {
    let (kind, message) = match rejection {
        store::Rejection::Invalid => return invalid(),
        store::Rejection::NotFound => return not_found(),
        store::Rejection::DestinationChanged => return destination_unavailable(),
        store::Rejection::Conflict => ("binding_conflict", "Workspace group bindings changed"),
        store::Rejection::PairingPending => {
            ("pairing_pending", "Group pairing has not been verified")
        }
        store::Rejection::PairingExpired => ("pairing_expired", "Group pairing expired"),
        store::Rejection::Limit => ("binding_limit", "Workspace group binding limit reached"),
    };
    RpcError::new(rpc_error_codes::RESOURCE_CONFLICT, message).with_data(json!({"kind": kind}))
}

fn storage(error: eyre::Report) -> RpcError {
    tracing::error!(%error, "Workspace group binding storage unavailable");
    RpcError::internal_error("Workspace group binding storage unavailable")
}
