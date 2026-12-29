use super::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::ops::Bound::{Excluded, Unbounded};

/// Optimistic deletion of an indexed document or episode.
#[derive(Debug, PartialEq, Eq)]
pub enum RecordDeleteOutcome {
    Deleted,
    NotFound,
    Conflict(String),
}

impl Record {
    /// Stable across loads, promotion, and deserialization of legacy timestamps.
    pub fn content_version(&self) -> Result<String> {
        let mut digest = Sha256::new();
        serde_json::to_writer(
            &mut digest,
            &(
                &self.id,
                self.kind,
                &self.source,
                &self.parent,
                self.timestamp,
                &self.title,
                &self.abstract_,
                &self.body,
                self.trust,
                &self.fingerprint,
            ),
        )?;
        Ok(format!("{:x}", digest.finalize()))
    }
}

impl RecallStore {
    /// Seek in redb key order. Limit scanned rows as well as matches, so a
    /// rare source or large bank cannot monopolize a blocking worker.
    pub fn record_page(
        &self,
        cursor: Option<&str>,
        source: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<Record>, Option<String>)> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(RECORDS_TABLE)?;
        let mut rows = table.range::<&str>((cursor.map_or(Unbounded, Excluded), Unbounded))?;
        let mut records = Vec::new();
        for scanned in 1..=256 {
            let Some(row) = rows.next() else { break };
            let (key, value) = row?;
            let record: Record = serde_json::from_str(value.value())?;
            if record.kind != RecordKind::Knowledge && source.is_none_or(|s| s == record.source) {
                records.push(record);
            }
            if scanned == 256 || records.len() >= limit {
                let next = rows.next().transpose()?.map(|_| key.value().to_owned());
                return Ok((records, next));
            }
        }
        Ok((records, None))
    }

    /// Keep at most a page plus one distinct source from the compact metadata.
    pub fn record_sources(
        &self,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<String>, Option<String>)> {
        let st = self
            .state
            .read()
            .map_err(|_| eyre::eyre!("Recall metadata lock poisoned"))?;
        let mut sources = BTreeSet::new();
        for item in st.meta.values() {
            if item.kind != RecordKind::Knowledge && cursor.is_none_or(|c| item.source.as_str() > c)
            {
                sources.insert(item.source.as_str());
                if sources.len() > limit.saturating_add(1) {
                    sources.pop_last();
                }
            }
        }
        let more = sources.len() > limit;
        let page: Vec<String> = sources.into_iter().take(limit).map(str::to_owned).collect();
        let cursor = if more { page.last().cloned() } else { None };
        Ok((page, cursor))
    }

    pub fn delete_record_if_version(&self, id: &str, version: &str) -> Result<RecordDeleteOutcome> {
        let txn = self.db.begin_write()?;
        {
            let table = txn.open_table(RECORDS_TABLE)?;
            let Some(value) = table.get(id)? else {
                return Ok(RecordDeleteOutcome::NotFound);
            };
            let record: Record = serde_json::from_str(value.value())?;
            if record.kind == RecordKind::Knowledge {
                return Ok(RecordDeleteOutcome::NotFound);
            }
            let current = record.content_version()?;
            if current != version {
                return Ok(RecordDeleteOutcome::Conflict(current));
            }
        }
        self.delete_in_transaction(txn, [id])?;
        if let Err(error) = self.compact_if_needed() {
            tracing::warn!(%error, "Recall index compaction failed after committed deletion");
        }
        Ok(RecordDeleteOutcome::Deleted)
    }

    /// Delete stale `RecordKind::Knowledge` records (e.g. bank entity pages removed
    /// or scrubbed empty during `memory/delete` or consolidation).
    pub fn delete_knowledge_records(&self, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let txn = self.db.begin_write()?;
        let mut to_delete = Vec::new();
        {
            let table = txn.open_table(RECORDS_TABLE)?;
            for id in ids {
                if let Some(value) = table.get(id.as_str())?
                    && let Ok(record) = serde_json::from_str::<Record>(value.value())
                    && record.kind == RecordKind::Knowledge
                {
                    to_delete.push(id.clone());
                }
            }
        }
        if to_delete.is_empty() {
            return Ok(0);
        }
        let count = to_delete.len();
        self.delete_in_transaction(txn, to_delete.iter().map(String::as_str))?;
        if let Err(error) = self.compact_if_needed() {
            tracing::warn!(%error, "Recall index compaction failed after knowledge pruning");
        }
        Ok(count)
    }
}
