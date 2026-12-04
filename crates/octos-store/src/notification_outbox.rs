//! Durable claims for outbound notifications. A provider write cannot be in
//! the same transaction as its receipt. Once claimed, an occurrence therefore
//! stays unconfirmed until an explicit outcome arrives; reopening the store
//! never makes it eligible for a second write.
use chrono::{DateTime, Utc};
use eyre::Result;
pub use octos_core::notifications::{DeliveryState, EventKind, Subscription};
use redb::{Database, ReadableTable, TableDefinition};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::Path;
use uuid::Uuid;

const SETTINGS: TableDefinition<&str, &str> = TableDefinition::new("notification_settings");
const DESTINATIONS: TableDefinition<&str, &str> = TableDefinition::new("notification_destinations");
const APPROVAL_TTLS: TableDefinition<&str, u32> =
    TableDefinition::new("notification_approval_ttls");
const EVENTS: TableDefinition<&str, &str> = TableDefinition::new("notification_events");
const OCCURRENCES: TableDefinition<&str, &str> = TableDefinition::new("notification_occurrences");
const RECENT: TableDefinition<(&str, i64, u128), &str> =
    TableDefinition::new("notification_recent");
const QUEUED: TableDefinition<&str, ()> = TableDefinition::new("notification_queued");

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Setting {
    pub revision: u64,
    pub subscription: Option<Subscription>,
    since: Option<DateTime<Utc>>,
}

/// Only stable reason codes cross the boundary to a delivery consumer.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SendResult {
    Confirmed,
    ProviderRefused,
    Disconnected,
    Unconfirmed,
}

/// All identifiers originate in Core. The payload has no field for message
/// text, tool arguments, model output, provider responses, or credentials.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Observation {
    pub kind: EventKind,
    pub occurrence_id: String,
    pub occurred_at: DateTime<Utc>,
    pub session_ref: Option<String>,
    pub approval_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<Uuid>,
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GroupApproval {
    pub group: crate::im_group_bindings::Group,
    pub claim: crate::im_group_bindings::Claim,
    pub destination_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Delivery {
    pub event_id: Uuid,
    pub source: String,
    pub destination_id: String,
    pub revision: u64,
    pub event: Observation,
    pub state: DeliveryState,
    pub outcome: Option<SendResult>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<GroupApproval>,
}

pub enum SetResult {
    Applied(Setting),
    Conflict,
}

/// The caller opens one store per installation and keys each source by its
/// authenticated owner, profile, resource kind and canonical resource id.
pub struct NotificationOutbox(Database);

fn read_json<T: DeserializeOwned>(
    table: &impl ReadableTable<&'static str, &'static str>,
    key: &str,
) -> Result<Option<T>> {
    Ok(table
        .get(key)?
        .map(|row| serde_json::from_str(row.value()))
        .transpose()?)
}

impl NotificationOutbox {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Database::create(path)?;
        let tx = db.begin_write()?;
        tx.open_table(SETTINGS)?;
        tx.open_table(APPROVAL_TTLS)?;
        tx.open_table(EVENTS)?;
        tx.open_table(OCCURRENCES)?;
        tx.open_table(QUEUED)?;
        tx.open_table(RECENT)?;
        tx.commit()?;
        Ok(Self(db))
    }

    pub fn open_existing(path: &Path) -> Result<Self> {
        Ok(Self(Database::open(path)?))
    }

    /// The binding key stays in its owner's profile. Only the random id is
    /// exposed to clients. Re-registering the same binding updates its TTL.
    pub fn register_destination(&self, binding: &str, ttl_secs: u32) -> Result<String> {
        let tx = self.0.begin_write()?;
        let mut bindings = tx.open_table(DESTINATIONS)?;
        let existing = bindings.get(binding)?.map(|value| value.value().to_owned());
        let id = match existing {
            Some(id) => id,
            None => {
                let id = format!("dest_{}", Uuid::new_v4());
                bindings.insert(binding, id.as_str())?;
                id
            }
        };
        tx.open_table(APPROVAL_TTLS)?
            .insert(id.as_str(), ttl_secs)?;
        drop(bindings);
        tx.commit()?;
        Ok(id)
    }

    pub fn setting(&self, source: &str) -> Result<Setting> {
        let tx = self.0.begin_read()?;
        let table = tx.open_table(SETTINGS)?;
        Ok(read_json(&table, source)?.unwrap_or_default())
    }

    pub fn set(
        &self,
        source: &str,
        revision: u64,
        subscription: Option<Subscription>,
        now: DateTime<Utc>,
    ) -> Result<SetResult> {
        let tx = self.0.begin_write()?;
        let mut settings = tx.open_table(SETTINGS)?;
        let mut row: Setting = read_json(&settings, source)?.unwrap_or_default();
        if row.subscription == subscription {
            return Ok(SetResult::Applied(row));
        }
        if row.revision != revision {
            return Ok(SetResult::Conflict);
        }
        row.revision = row
            .revision
            .checked_add(1)
            .ok_or_else(|| eyre::eyre!("notification revision exhausted"))?;
        row.since = Some(now);
        row.subscription = subscription;
        settings.insert(source, serde_json::to_string(&row)?.as_str())?;
        drop(settings);
        tx.commit()?;
        Ok(SetResult::Applied(row))
    }

    /// The occurrence id names the original runtime event, including across replay.
    pub fn enqueue(
        &self,
        source: &str,
        mut event: Observation,
        now: DateTime<Utc>,
        direct: Option<GroupApproval>,
    ) -> Result<Option<Uuid>> {
        let tx = self.0.begin_write()?;
        let settings = tx.open_table(SETTINGS)?;
        let (group, setting) = match direct {
            Some(group) if event.kind == EventKind::ApprovalRequested => {
                let setting = Setting {
                    revision: group.claim.revision,
                    since: Some(event.occurred_at),
                    subscription: Some(Subscription {
                        destination_id: group.destination_id.clone(),
                        events: [EventKind::ApprovalRequested].into(),
                    }),
                };
                (Some(group), Some(setting))
            }
            Some(_) => return Ok(None),
            None => (None, read_json(&settings, source)?),
        };
        let Some(Setting {
            subscription: Some(subscription),
            revision,
            since,
        }) = setting
        else {
            return Ok(None);
        };
        if event.kind == EventKind::ApprovalRequested {
            let ttls = tx.open_table(APPROVAL_TTLS)?;
            if let Some(ttl) = ttls.get(subscription.destination_id.as_str())? {
                let bound = event.occurred_at + chrono::TimeDelta::seconds(i64::from(ttl.value()));
                event.expires_at = Some(
                    event
                        .expires_at
                        .map_or(bound, |deadline| deadline.min(bound)),
                );
            }
            if event.expires_at.is_none() || event.approval_id.is_none() {
                return Ok(None);
            }
        }
        if !subscription.events.contains(&event.kind)
            || since.is_none_or(|since| event.occurred_at < since)
            || event.expires_at.is_some_and(|expiry| expiry <= now)
        {
            return Ok(None);
        }
        let key = serde_json::to_string(&(
            source,
            event.kind,
            &event.occurrence_id,
            &subscription.destination_id,
        ))?;
        let mut occurrences = tx.open_table(OCCURRENCES)?;
        if occurrences.get(key.as_str())?.is_some() {
            return Ok(None);
        }
        let event_id = Uuid::new_v4();
        let id = event_id.to_string();
        let row = Delivery {
            event_id,
            source: source.into(),
            destination_id: subscription.destination_id,
            revision,
            event,
            state: DeliveryState::Queued,
            outcome: None,
            updated_at: now,
            group,
        };
        occurrences.insert(key.as_str(), id.as_str())?;
        drop(occurrences);
        drop(settings);
        tx.open_table(EVENTS)?
            .insert(id.as_str(), serde_json::to_string(&row)?.as_str())?;
        tx.open_table(RECENT)?.insert(
            (
                source,
                row.event.occurred_at.timestamp_micros(),
                event_id.as_u128(),
            ),
            id.as_str(),
        )?;
        tx.open_table(QUEUED)?.insert(id.as_str(), ())?;
        tx.commit()?;
        Ok(Some(event_id))
    }

    pub fn recent(&self, source: &str) -> Result<Vec<Delivery>> {
        let tx = self.0.begin_read()?;
        let index = tx.open_table(RECENT)?;
        let rows = tx.open_table(EVENTS)?;
        let range = (source, i64::MIN, 0u128)..=(source, i64::MAX, u128::MAX);
        index
            .range(range)?
            .rev()
            .take(20)
            .map(|entry| {
                let (_, id) = entry?;
                read_json(&rows, id.value())?
                    .ok_or_else(|| eyre::eyre!("indexed notification missing"))
            })
            .collect()
    }

    pub fn queued(&self, limit: usize) -> Result<Vec<Uuid>> {
        let tx = self.0.begin_read()?;
        let table = tx.open_table(QUEUED)?;
        table
            .iter()?
            .take(limit)
            .map(|item| Ok(Uuid::parse_str(item?.0.value())?))
            .collect()
    }

    pub fn get(&self, event_id: Uuid) -> Result<Option<Delivery>> {
        let tx = self.0.begin_read()?;
        let table = tx.open_table(EVENTS)?;
        read_json(&table, &event_id.to_string())
    }

    /// A subscription edit and a send claim serialize on this transaction.
    /// A crash after the commit leaves no queued id for a retry.
    pub fn claim(&self, event_id: Uuid, now: DateTime<Utc>) -> Result<Option<Delivery>> {
        let id = event_id.to_string();
        let tx = self.0.begin_write()?;
        if tx.open_table(QUEUED)?.remove(id.as_str())?.is_none() {
            return Ok(None);
        }
        let mut events = tx.open_table(EVENTS)?;
        let mut row: Delivery =
            read_json(&events, &id)?.ok_or_else(|| eyre::eyre!("queued notification missing"))?;
        let revoked = row.group.is_none()
            && read_json::<Setting>(&tx.open_table(SETTINGS)?, &row.source)?
                .ok_or_else(|| eyre::eyre!("notification setting missing"))?
                .revision
                != row.revision;
        row.state = if revoked {
            DeliveryState::Revoked
        } else if row.event.expires_at.is_some_and(|expiry| expiry <= now) {
            DeliveryState::Expired
        } else {
            DeliveryState::Unconfirmed
        };
        row.updated_at = now;
        events.insert(id.as_str(), serde_json::to_string(&row)?.as_str())?;
        drop(events);
        tx.commit()?;
        Ok((row.state == DeliveryState::Unconfirmed).then_some(row))
    }

    pub fn finish(&self, event_id: Uuid, outcome: SendResult, now: DateTime<Utc>) -> Result<()> {
        let id = event_id.to_string();
        let tx = self.0.begin_write()?;
        let mut events = tx.open_table(EVENTS)?;
        let mut row: Delivery =
            read_json(&events, &id)?.ok_or_else(|| eyre::eyre!("notification missing"))?;
        if row.state != DeliveryState::Unconfirmed || row.outcome.is_some() {
            eyre::ensure!(
                row.outcome == Some(outcome),
                "notification was not claimed or already has another outcome"
            );
            return Ok(());
        }
        row.state = match outcome {
            SendResult::Confirmed => DeliveryState::Delivered,
            SendResult::ProviderRefused | SendResult::Disconnected => DeliveryState::Failed,
            SendResult::Unconfirmed => DeliveryState::Unconfirmed,
        };
        row.outcome = Some(outcome);
        row.updated_at = now;
        events.insert(id.as_str(), serde_json::to_string(&row)?.as_str())?;
        drop(events);
        tx.commit()?;
        Ok(())
    }
}
