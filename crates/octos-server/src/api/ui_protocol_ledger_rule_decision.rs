//! A card decision is visible once both its event and its rule are durable.
use super::*;
use octos_store::resource_rules::DecisionRef;
use std::io::{Error, Result as IoResult, Seek, SeekFrom};

impl UiProtocolLedger {
    pub(crate) fn append_rule_decision(
        &self,
        notification: UiNotification,
        from: ConnectionId,
        change: PreparedChange,
    ) -> Result<LedgeredUiProtocolEvent, LedgerError> {
        let event = UiProtocolLedgerEvent::Notification(notification);
        self.append_with_change(
            self.write_store(event.session_id())?,
            event,
            Some(from),
            Some(change),
        )
    }
}

pub(super) fn committed(line: &str, record: &LedgerDiskRecord) -> IoResult<bool> {
    #[derive(Deserialize)]
    struct Header {
        workspace_rule: DecisionRef,
    }
    let UiProtocolLedgerEvent::Notification(UiNotification::ApprovalDecided(event)) = &record.event
    else {
        return Err(Error::new(
            std::io::ErrorKind::InvalidData,
            "unexpected provisional ledger event",
        ));
    };
    let header: Header = serde_json::from_str(line)?;
    header
        .workspace_rule
        .committed(&event.session_id.0, event.approval_id.0)
        .map_err(Error::other)
}

pub(super) enum WriteError {
    Unchanged(Error),
    Unavailable(Error),
}

impl From<Error> for WriteError {
    fn from(error: Error) -> Self {
        Self::Unavailable(error)
    }
}

pub(super) fn write_record(
    path: &Path,
    session: &mut SessionLedger,
    mut record: LedgerDiskRecord,
    change: Option<PreparedChange>,
    _session_id: &SessionKey,
) -> Result<u64, WriteError> {
    #[derive(Serialize)]
    struct Conditional<'a> {
        #[serde(flatten)]
        row: &'a LedgerDiskRecord,
        workspace_rule: &'a DecisionRef,
    }
    let decision = matches!(
        &record.event,
        UiProtocolLedgerEvent::Notification(UiNotification::ApprovalDecided(_))
    );
    let mut options = OpenOptions::new();
    options.create(!decision || session.active_log_bytes == 0);
    if change.is_some() {
        options.write(true);
    } else {
        options.append(true);
    }
    let mut file = options.open(path).map_err(|e| {
        if decision {
            WriteError::Unchanged(e)
        } else {
            e.into()
        }
    })?;
    // An open failure can be retried even for ordinary decisions. Never replace a missing
    // segment or use a substituted/truncated file to acknowledge a pending approval.
    if decision {
        let len = if change.is_some() {
            file.seek(SeekFrom::End(0))
        } else {
            file.metadata().map(|m| m.len())
        }
        .map_err(WriteError::Unchanged)?;
        if len != session.active_log_bytes {
            return Err(WriteError::Unchanged(Error::other(
                "active approval log length changed",
            )));
        }
    }
    let (mut bytes, pending) = if let Some(mut change) = change {
        let reference = change
            .record
            .take()
            .ok_or_else(|| Error::other("missing workspace rule reference"))?;
        record.v = 0;
        let bytes = serde_json::to_vec(&Conditional {
            row: &record,
            workspace_rule: &reference,
        })
        .map_err(Error::other)?;
        // The open descriptor is positioned immediately after the verified segment.
        const PREFIX: &[u8] = br#"{"v":"#;
        if !bytes
            .strip_prefix(PREFIX)
            .is_some_and(|rest| rest.starts_with(b"0,"))
        {
            return Err(Error::other("invalid provisional decision header").into());
        }
        let offset = session.active_log_bytes + PREFIX.len() as u64;
        (bytes, Some((change, reference, offset)))
    } else {
        (serde_json::to_vec(&record).map_err(Error::other)?, None)
    };
    bytes.push(b'\n');
    let count = match record.append_bytes(path, &mut file, session, &bytes, _session_id) {
        Ok(count) => count,
        Err(error) if pending.is_some() => {
            file.set_len(session.active_log_bytes)?;
            file.sync_data()?;
            session.pending_rollback = None;
            return Err(WriteError::Unchanged(error));
        }
        Err(error) => return Err(error.into()),
    };
    if let Some((change, reference, offset)) = pending {
        // The complete event is on disk, but replay ignores it unless this transaction commits.
        if let Err(error) = change.commit() {
            let UiProtocolLedgerEvent::Notification(UiNotification::ApprovalDecided(event)) =
                &record.event
            else {
                return Err(Error::other(error).into());
            };
            if !reference
                .committed(&event.session_id.0, event.approval_id.0)
                .map_err(Error::other)?
            {
                file.set_len(session.active_log_bytes)?;
                file.sync_data()?;
                return Err(WriteError::Unchanged(Error::other(error)));
            }
        }
        // Promote the disk row to ordinary v1. A crash or an I/O error here leaves it
        // readable via the committed receipt, including before the next snapshot.
        if let Err(error) = file
            .seek(SeekFrom::Start(offset))
            .and_then(|_| file.write_all(b"1"))
        {
            warn!(%error, "workspace decision will replay from its committed receipt");
        }
    }
    Ok(count)
}

impl LedgerDiskRecord {
    fn append_bytes(
        &self,
        path: &Path,
        file: &mut fs::File,
        session: &mut SessionLedger,
        bytes: &[u8],
        _session_id: &SessionKey,
    ) -> IoResult<u64> {
        #[cfg(test)]
        notify_write_record_hook(_session_id);
        let count = append_complete_record(path, file, &mut session.pending_rollback, bytes)?;
        #[cfg(test)]
        if let Some(error) =
            injected_ledger_write_error(path.parent().expect("session log directory"), true)
        {
            return Err(error);
        }
        if is_durable_barrier_event(&self.event) {
            file.sync_data()?;
        }
        #[cfg(unix)]
        if self.v == 0 && session.active_log_bytes == 0 {
            // A new segment's directory entry must survive alongside the SQLite commit.
            fs::File::open(path.parent().expect("session log directory"))?.sync_all()?;
        }
        Ok(count)
    }
}
