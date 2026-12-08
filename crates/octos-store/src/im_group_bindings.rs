//! Authority and durable admission decisions for verified IM group events.
//! The caller authenticates workspace ownership and provider proofs before
//! constructing these inputs. Keep one store for all profiles of a server.

use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use redb::{Database, ReadableTable, Table, TableDefinition};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{collections::BTreeMap, path::Path};
use uuid::Uuid;

pub use octos_ui_protocol::im_group_bindings::{Platform, Role};

const ROWS: TableDefinition<&str, &str> = TableDefinition::new("im_group_bindings_v1");
const EXPIRY: TableDefinition<(i64, &str), ()> = TableDefinition::new("im_group_expiry_v1");
const MAX_MEMBERS: usize = 64;
const MAX_BINDINGS: usize = 16;
const MAX_PENDING: usize = 4;
const MAX_ID: usize = 256;
const PAIRING_TTL: TimeDelta = TimeDelta::minutes(5);
const MESSAGE_TTL: TimeDelta = TimeDelta::hours(24);
const DENIAL_WINDOW: TimeDelta = TimeDelta::seconds(60);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Workspace {
    pub owner: String,
    pub profile: String,
    pub workspace_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Installation {
    pub platform: Platform,
    pub bot: String,
    pub tenant: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Destination {
    pub id: String,
    pub installation: Installation,
    pub sender_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Group {
    pub installation: Installation,
    pub id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct VerifiedGroup {
    pub group: Group,
    pub label: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Pairing {
    pub id: Uuid,
    pub challenge: Uuid,
    pub destination: Destination,
    pub expires_at: DateTime<Utc>,
    pub verified: Option<VerifiedGroup>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Binding {
    pub id: Uuid,
    pub workspace: Workspace,
    pub group: VerifiedGroup,
    pub destination: Destination,
    pub members: BTreeMap<String, Role>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub member_users: BTreeMap<String, String>,
    pub revision: u64,
    pub activated_at: DateTime<Utc>,
}

/// One bounded workspace collection. Its revision covers roster changes and
/// revocations, while observed pairings can change without changing the roster.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkspaceBindings {
    pub revision: u64,
    pub bindings: Vec<Binding>,
    pub pairings: Vec<Pairing>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Mutation {
    Pair(Destination),
    Set {
        target: Target,
        destination: Destination,
        expected_revision: u64,
        members: BTreeMap<String, Role>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        member_users: BTreeMap<String, String>,
    },
    Revoke {
        binding_id: Uuid,
        expected_revision: u64,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Target {
    Pairing(Uuid),
    Binding(Uuid),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum AppliedChange {
    Pairing(Pairing),
    Binding(Binding),
    Revoked { id: Uuid, revision: u64 },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Rejection {
    Invalid,
    NotFound,
    PairingPending,
    PairingExpired,
    Conflict,
    Limit,
    DestinationChanged,
}

#[derive(Deserialize, Serialize)]
struct RecordedRequest {
    mutation: Mutation,
    result: AppliedChange,
}

/// Constructed by an adapter after verifying the original provider message
/// and its mention. This contains routing metadata only.
pub struct Message<'a> {
    pub group: &'a Group,
    pub id: &'a str,
    pub sender_id: &'a str,
    pub sent_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Claim {
    pub binding_id: Uuid,
    pub revision: u64,
    pub turn_id: Uuid,
    pub sender_id: String,
    pub message_id: String,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Decision {
    Ignore,
    Deny,
    Admit(Claim),
    /// The caller can reconcile this turn, but must not run it again.
    Replay(Claim),
}

pub struct GroupBindings(Database);

impl GroupBindings {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Database::create(path)?;
        let tx = db.begin_write()?;
        tx.open_table(ROWS)?;
        tx.open_table(EXPIRY)?;
        tx.commit()?;
        Ok(Self(db))
    }

    pub fn list(&self, workspace: &Workspace, now: DateTime<Utc>) -> Result<WorkspaceBindings> {
        let tx = self.0.begin_read()?;
        let table = tx.open_table(ROWS)?;
        let mut state: WorkspaceBindings =
            load(&table, &workspace_key(workspace)?)?.unwrap_or_default();
        state.pairings.retain(|pair| pair.expires_at > now);
        Ok(state)
    }

    pub fn set_destination(
        &self,
        workspace: &Workspace,
        request_id: &str,
        target: &Target,
    ) -> Result<Result<(Destination, bool), Rejection>> {
        let tx = self.0.begin_read()?;
        let table = tx.open_table(ROWS)?;
        let request_key = key("request", &(workspace, request_id))?;
        if let Some(previous) = load::<RecordedRequest>(&table, &request_key)? {
            return Ok(match previous.mutation {
                Mutation::Set {
                    target: original,
                    destination,
                    ..
                } if original == *target => Ok((destination, true)),
                _ => Err(Rejection::Conflict),
            });
        }
        let state: WorkspaceBindings =
            load(&table, &workspace_key(workspace)?)?.unwrap_or_default();
        let destination = match target {
            Target::Pairing(id) => state
                .pairings
                .into_iter()
                .find(|p| p.id == *id)
                .map(|p| p.destination),
            Target::Binding(id) => state
                .bindings
                .into_iter()
                .find(|b| b.id == *id)
                .map(|b| b.destination),
        };
        Ok(destination
            .map(|destination| (destination, false))
            .ok_or(Rejection::NotFound))
    }

    pub fn repeated_pairing(
        &self,
        workspace: &Workspace,
        request_id: &str,
        destination_id: &str,
    ) -> Result<Result<Option<AppliedChange>, Rejection>> {
        let tx = self.0.begin_read()?;
        let table = tx.open_table(ROWS)?;
        let request_key = key("request", &(workspace, request_id))?;
        Ok(match load::<RecordedRequest>(&table, &request_key)? {
            Some(previous) => match previous.mutation {
                Mutation::Pair(destination) if destination.id == destination_id => {
                    Ok(Some(previous.result))
                }
                _ => Err(Rejection::Conflict),
            },
            None => Ok(None),
        })
    }

    pub fn mutate(
        &self,
        workspace: &Workspace,
        request_id: &str,
        mutation: Mutation,
        now: DateTime<Utc>,
    ) -> Result<Result<AppliedChange, Rejection>> {
        if !identifier(request_id) {
            return Ok(Err(Rejection::Invalid));
        }
        self.write(|table, _| {
            let request_key = key("request", &(workspace, request_id))?;
            if let Some(previous) = load::<RecordedRequest>(table, &request_key)? {
                return Ok(if previous.mutation == mutation {
                    Ok(previous.result)
                } else {
                    Err(Rejection::Conflict)
                });
            }
            let workspace_key = workspace_key(workspace)?;
            let mut state: WorkspaceBindings = load(table, &workspace_key)?.unwrap_or_default();
            let result = match &mutation {
                Mutation::Pair(destination) => {
                    pair(table, workspace, &mut state, destination, now)?
                }
                Mutation::Set {
                    target,
                    destination,
                    expected_revision,
                    members,
                    member_users,
                } if *expected_revision == state.revision => set(
                    table,
                    workspace,
                    &mut state,
                    target,
                    destination,
                    members,
                    member_users,
                    now,
                )?,
                Mutation::Revoke {
                    binding_id,
                    expected_revision,
                } if *expected_revision == state.revision => {
                    revoke(table, &mut state, *binding_id)?
                }
                _ => Err(Rejection::Conflict),
            };
            if let Ok(result) = &result {
                save(table, &workspace_key, &state)?;
                save(
                    table,
                    &request_key,
                    &RecordedRequest {
                        mutation,
                        result: result.clone(),
                    },
                )?;
            }
            Ok(result)
        })
    }

    /// A forwarded, edited, anonymous, or unaddressed event never reaches
    /// this method. Compare the verified sender to the exact private identity
    /// that owns the challenge, including the provider installation and tenant.
    pub fn prove(
        &self,
        challenge: Uuid,
        message: &Message<'_>,
        group_label: String,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        if !valid_group(message.group)
            || !identifier(message.sender_id)
            || !identifier(message.id)
            || group_label.chars().count() > MAX_ID
        {
            return Ok(false);
        }
        self.write(|table, _| {
            let challenge_key = key("challenge", &challenge)?;
            let Some(workspace) = load::<Workspace>(table, &challenge_key)? else {
                return Ok(false);
            };
            let workspace_key = workspace_key(&workspace)?;
            let mut state: WorkspaceBindings = load(table, &workspace_key)?.unwrap_or_default();
            let pair = state.pairings.iter_mut().find(|p| p.challenge == challenge);
            let Some(pair) = pair else { return Ok(false) };
            if pair.expires_at <= now
                || message.sent_at < pair.expires_at - PAIRING_TTL
                || message.sent_at > now
                || pair.destination.installation != message.group.installation
                || pair.destination.sender_id != message.sender_id
                || pair.verified.is_some()
            {
                return Ok(false);
            }
            pair.verified = Some(VerifiedGroup {
                group: message.group.clone(),
                label: group_label,
            });
            save(table, &workspace_key, &state)?;
            table.remove(challenge_key.as_str())?;
            Ok(true)
        })
    }

    pub fn claim(&self, message: &Message<'_>) -> Result<Decision> {
        self.claim_with_clock(message, Utc::now)
    }

    pub fn binding(&self, group: &Group) -> Result<Option<Binding>> {
        let tx = self.0.begin_read()?;
        let table = tx.open_table(ROWS)?;
        find_binding(&table, group)
    }

    pub fn current(&self, group: &Group, claim: &Claim) -> Result<Option<Binding>> {
        let tx = self.0.begin_read()?;
        let table = tx.open_table(ROWS)?;
        Ok(find_binding(&table, group)?.filter(|binding| {
            binding.id == claim.binding_id
                && binding.revision == claim.revision
                && binding.members.get(&claim.sender_id) == Some(&Role::Dispatch)
        }))
    }

    fn claim_with_clock(
        &self,
        message: &Message<'_>,
        clock: impl FnOnce() -> DateTime<Utc>,
    ) -> Result<Decision> {
        if !valid_group(message.group) || !identifier(message.sender_id) || !identifier(message.id)
        {
            return Ok(Decision::Ignore);
        }
        self.write(|table, expiry| {
            // This sample must follow writer acquisition, just like the persisted clock update.
            let now = clock();
            if message.sent_at > now
                || now.signed_duration_since(message.sent_at) >= MESSAGE_TTL
                || load::<DateTime<Utc>>(table, "message_clock")?.is_some_and(|seen| now < seen)
            {
                return Ok(Decision::Ignore);
            }
            save(table, "message_clock", &now)?;
            prune(table, expiry, now)?;
            let event_key = key("event", &(message.group, message.id))?;
            if let Some(previous) = load::<Option<Claim>>(table, &event_key)? {
                return Ok(previous.map_or(Decision::Ignore, Decision::Replay));
            }
            let Some(binding) = find_binding(table, message.group)? else {
                return Ok(Decision::Ignore);
            };
            if message.sent_at < binding.activated_at {
                return Ok(Decision::Ignore);
            }
            if binding.members.get(message.sender_id) == Some(&Role::Dispatch) {
                let claim = Claim {
                    binding_id: binding.id,
                    revision: binding.revision,
                    turn_id: Uuid::new_v4(),
                    sender_id: message.sender_id.into(),
                    message_id: message.id.into(),
                };
                save(table, &event_key, &Some(&claim))?;
                expires(expiry, &event_key, message.sent_at + MESSAGE_TTL)?;
                return Ok(Decision::Admit(claim));
            }
            let denial_key = key("denial", &(message.group, message.sender_id))?;
            let previous = load::<DateTime<Utc>>(table, &denial_key)?;
            let eligible = previous.is_none_or(|at| now.signed_duration_since(at) >= DENIAL_WINDOW);
            save(table, &event_key, &Option::<Claim>::None)?;
            expires(expiry, &event_key, message.sent_at + MESSAGE_TTL)?;
            if eligible {
                if let Some(at) = previous {
                    expiry
                        .remove(((at + DENIAL_WINDOW).timestamp_millis(), denial_key.as_str()))?;
                }
                save(table, &denial_key, &now)?;
                expires(expiry, &denial_key, now + DENIAL_WINDOW)?;
            }
            Ok(if eligible {
                Decision::Deny
            } else {
                Decision::Ignore
            })
        })
    }
    fn write<T>(
        &self,
        f: impl FnOnce(&mut Table<'_, &str, &str>, &mut Table<'_, (i64, &str), ()>) -> Result<T>,
    ) -> Result<T> {
        let tx = self.0.begin_write()?;
        let result = f(&mut tx.open_table(ROWS)?, &mut tx.open_table(EXPIRY)?)?;
        tx.commit()?;
        Ok(result)
    }
}

fn expires(table: &mut Table<'_, (i64, &str), ()>, row: &str, at: DateTime<Utc>) -> Result<()> {
    table.insert((at.timestamp_millis(), row), ())?;
    Ok(())
}

fn prune(
    table: &mut Table<'_, &str, &str>,
    expiry: &mut Table<'_, (i64, &str), ()>,
    now: DateTime<Utc>,
) -> Result<()> {
    let mut expired = Vec::new();
    for entry in expiry.iter()?.take(128) {
        let (key, _) = entry?;
        let (at, row) = key.value();
        if at >= now.timestamp_millis() {
            break;
        }
        expired.push((at, row.to_owned()));
    }
    for (at, row) in expired {
        table.remove(row.as_str())?;
        expiry.remove((at, row.as_str()))?;
    }
    Ok(())
}

fn pair(
    table: &mut Table<'_, &str, &str>,
    workspace: &Workspace,
    state: &mut WorkspaceBindings,
    destination: &Destination,
    now: DateTime<Utc>,
) -> Result<Result<AppliedChange, Rejection>> {
    if !identifier(&destination.id)
        || !identifier(&destination.sender_id)
        || !valid_installation(&destination.installation)
    {
        return Ok(Err(Rejection::Invalid));
    }
    for pair in &state.pairings {
        if pair.expires_at <= now {
            table.remove(key("challenge", &pair.challenge)?.as_str())?;
        }
    }
    state.pairings.retain(|pair| pair.expires_at > now);
    if state.pairings.len() >= MAX_PENDING {
        return Ok(Err(Rejection::Limit));
    }
    let pair = Pairing {
        id: Uuid::new_v4(),
        challenge: Uuid::new_v4(),
        destination: destination.clone(),
        expires_at: now + PAIRING_TTL,
        verified: None,
    };
    save(table, &key("challenge", &pair.challenge)?, workspace)?;
    state.pairings.push(pair.clone());
    Ok(Ok(AppliedChange::Pairing(pair)))
}

fn set(
    table: &mut Table<'_, &str, &str>,
    workspace: &Workspace,
    state: &mut WorkspaceBindings,
    target: &Target,
    destination: &Destination,
    members: &BTreeMap<String, Role>,
    member_users: &BTreeMap<String, String>,
    now: DateTime<Utc>,
) -> Result<Result<AppliedChange, Rejection>> {
    if members.len() > MAX_MEMBERS
        || !members.keys().all(|id| identifier(id))
        || !member_users
            .iter()
            .all(|(sender_id, user_id)| members.contains_key(sender_id) && identifier(user_id))
    {
        return Ok(Err(Rejection::Invalid));
    }
    let revision = next_revision(state)?;
    let binding = match target {
        Target::Pairing(id) => {
            let Some(index) = state.pairings.iter().position(|pair| pair.id == *id) else {
                return Ok(Err(Rejection::NotFound));
            };
            let pair = &state.pairings[index];
            if pair.expires_at <= now {
                return Ok(Err(Rejection::PairingExpired));
            }
            if pair.destination != *destination {
                return Ok(Err(Rejection::DestinationChanged));
            }
            let Some(group) = &pair.verified else {
                return Ok(Err(Rejection::PairingPending));
            };
            if state.bindings.len() >= MAX_BINDINGS {
                return Ok(Err(Rejection::Limit));
            }
            let group_key = key("group", &group.group)?;
            if table.get(group_key.as_str())?.is_some() {
                return Ok(Err(Rejection::Conflict));
            }
            let binding = Binding {
                id: Uuid::new_v4(),
                workspace: workspace.clone(),
                group: group.clone(),
                destination: destination.clone(),
                members: members.clone(),
                member_users: member_users.clone(),
                revision,
                activated_at: now,
            };
            save(table, &group_key, &(workspace, binding.id))?;
            state.pairings.remove(index);
            state.bindings.push(binding.clone());
            binding
        }
        Target::Binding(id) => {
            let Some(binding) = state.bindings.iter_mut().find(|binding| binding.id == *id) else {
                return Ok(Err(Rejection::NotFound));
            };
            if binding.destination != *destination {
                return Ok(Err(Rejection::DestinationChanged));
            }
            binding.members.clone_from(members);
            binding.member_users.clone_from(member_users);
            binding.revision = revision;
            binding.clone()
        }
    };
    state.revision = revision;
    Ok(Ok(AppliedChange::Binding(binding)))
}

fn revoke(
    table: &mut Table<'_, &str, &str>,
    state: &mut WorkspaceBindings,
    id: Uuid,
) -> Result<Result<AppliedChange, Rejection>> {
    let Some(index) = state.bindings.iter().position(|binding| binding.id == id) else {
        return Ok(Err(Rejection::NotFound));
    };
    let revision = next_revision(state)?;
    let binding = state.bindings.remove(index);
    table.remove(key("group", &binding.group.group)?.as_str())?;
    state.revision = revision;
    Ok(Ok(AppliedChange::Revoked { id, revision }))
}

fn find_binding(
    table: &impl ReadableTable<&'static str, &'static str>,
    group: &Group,
) -> Result<Option<Binding>> {
    let Some((workspace, id)) = load::<(Workspace, Uuid)>(table, &key("group", group)?)? else {
        return Ok(None);
    };
    let state: WorkspaceBindings = load(table, &workspace_key(&workspace)?)?
        .ok_or_else(|| eyre::eyre!("group workspace index unavailable"))?;
    let binding = state
        .bindings
        .into_iter()
        .find(|binding| {
            binding.id == id && binding.group.group == *group && binding.workspace == workspace
        })
        .ok_or_else(|| eyre::eyre!("group binding index unavailable"))?;
    Ok(Some(binding))
}

fn valid_group(group: &Group) -> bool {
    valid_installation(&group.installation) && identifier(&group.id)
}

fn valid_installation(installation: &Installation) -> bool {
    identifier(&installation.bot)
        && match installation.platform {
            Platform::Telegram => installation.tenant.is_none(),
            Platform::Feishu => installation.tenant.as_deref().is_some_and(identifier),
        }
}

fn identifier(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID && id.trim() == id && !id.chars().any(char::is_control)
}

fn next_revision(state: &WorkspaceBindings) -> Result<u64> {
    state
        .revision
        .checked_add(1)
        .ok_or_else(|| eyre::eyre!("group binding revision exhausted"))
}

fn workspace_key(workspace: &Workspace) -> Result<String> {
    key("workspace", workspace)
}

fn key(prefix: &str, value: &impl Serialize) -> Result<String> {
    Ok(format!("{prefix}:{}", serde_json::to_string(value)?))
}

fn load<T: DeserializeOwned>(
    table: &impl ReadableTable<&'static str, &'static str>,
    key: &str,
) -> Result<Option<T>> {
    Ok(table
        .get(key)?
        .map(|row| serde_json::from_str(row.value()))
        .transpose()?)
}

fn save(table: &mut Table<'_, &str, &str>, key: &str, value: &impl Serialize) -> Result<()> {
    table.insert(key, serde_json::to_string(value)?.as_str())?;
    Ok(())
}
