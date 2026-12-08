use octos_ui_protocol::ui_protocol::{HydrateMessageChunk, HydrateMessageCursor};

async fn send_hydrate_result(
    ws: &WsConnection,
    id: String,
    result: SessionHydrateResult,
    complete_messages: bool,
) {
    let request_id = id.clone();
    let frame =
        tokio::task::spawn_blocking(move || hydrate_frame(&request_id, result, complete_messages))
        .await
        .unwrap_or_else(|error| {
            Err(RpcError::internal_error(format!(
                "hydrate encoding failed: {error}"
            )))
        });
    deliver_hydrate_frame(ws, id, frame);
}

fn deliver_hydrate_frame(ws: &WsConnection, id: String, frame: Result<String, RpcError>) {
    let delivery = match frame {
        Ok(text) => ws.send_lifecycle(WsMessage::text(text)),
        Err(error) => match bounded_hydrate_json(&RpcErrorResponse::new(Some(id.clone()), error)) {
            Ok(Some(text)) => ws.send_lifecycle(WsMessage::text(text)),
            _ => send_minimal_rpc_error_fallback(ws, Some(id)),
        },
    };
    if let Err(error) = delivery {
        warn!(?error, "failed to deliver hydrate response");
    }
}

fn hydrate_budget_error() -> RpcError {
    super::ui_protocol_ledger::hydrate_references_error(
        "response_bytes_limit",
        Some(MAX_TEXT_FRAME_BYTES),
    )
}

// Stop serialization at the transport limit, including JSON escaping and the request id.
fn bounded_hydrate_json(frame: &impl Serialize) -> Result<Option<String>, RpcError> {
    struct Buffer(Vec<u8>);
    impl std::io::Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > MAX_TEXT_FRAME_BYTES - self.0.len() {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut buf = Buffer(Vec::new());
    match serde_json::to_writer(&mut buf, frame) {
        Ok(()) => Ok(Some(
            String::from_utf8(buf.0).expect("serde_json writes UTF-8"),
        )),
        Err(e) if e.io_error_kind() == Some(std::io::ErrorKind::WriteZero) => Ok(None),
        Err(e) => Err(RpcError::internal_error(format!(
            "hydrate encoding failed: {e}"
        ))),
    }
}

struct WholeRows<'a, T> {
    head: &'a [T],
    tail: &'a [T],
    omitted: usize,
    recovery: Option<HydrateMessageCursor>,
}

impl<'a, T> WholeRows<'a, T> {
    fn window(rows: &'a [T], divisor: usize, protected: usize) -> Self {
        let keep = (rows.len() / divisor).max(protected);
        let tail = keep.div_ceil(2).max(protected);
        Self {
            head: &rows[..keep - tail],
            tail: &rows[rows.len() - tail..],
            omitted: rows.len() - keep,
            recovery: None,
        }
    }
}

impl<T: Serialize> Serialize for WholeRows<'_, T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(None)?;
        for row in self.head {
            seq.serialize_element(row)?;
        }
        if self.omitted > 0 {
            let mut gap = json!({"count":self.omitted,"head_kept":self.head.len(),"tail_kept":self.tail.len()});
            if let Some(cursor) = &self.recovery {
                gap["message_cursor"] = json!(cursor);
            }
            seq.serialize_element(&json!({"__octos_preview_omitted__":gap}))?;
        }
        for row in self.tail {
            seq.serialize_element(row)?;
        }
        seq.end()
    }
}

fn message_range(rows: &[HydratedMessage], snapshot: &UiCursor) -> Option<HydrateMessageCursor> {
    Some(HydrateMessageCursor {
        snapshot: snapshot.clone(),
        seq: usize::try_from(rows.first()?.seq).ok()?,
        offset: 0,
        through_seq: usize::try_from(rows.last()?.seq).ok()?,
        through_persisted_at: rows.last()?.persisted_at,
    })
}

fn hydrate_frame(
    id: &str,
    mut result: SessionHydrateResult,
    complete_messages: bool,
) -> Result<String, RpcError> {
    if let Some(text) = bounded_hydrate_json(&RpcResponse::success(id, &result))? {
        return Ok(text);
    }
    // A complete export returns the whole history or FRAME_TOO_LARGE, never a preview.
    if complete_messages {
        return Err(app_ui_codec::frame_too_large_error());
    }
    #[derive(Serialize)]
    struct Preview<'a> {
        #[serde(flatten)]
        fixed: &'a SessionHydrateResult,
        #[serde(skip_serializing_if = "Option::is_none")]
        messages: Option<WholeRows<'a, HydratedMessage>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        threads: Option<WholeRows<'a, ThreadGraphEntry>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        turns: Option<WholeRows<'a, HydratedTurn>>,
    }
    // All replay views describe the same ledger. Let clients rebuild from transcript
    // rows instead of exposing partial tool/event windows with intact checkpoints.
    result.replayed_projection_envelopes = None;
    result.projection_thread_sequences = None;
    result.replayed_envelopes = None;
    result.replayed_tool_envelopes = None;
    if let Some(text) = bounded_hydrate_json(&RpcResponse::success(id, &result))? {
        return Ok(text);
    }
    let messages = result.messages.take();
    let turns = result.turns.take();
    let threads = result.threads.take();
    let rows = messages.as_deref().unwrap_or_default();
    let last_user = rows.iter().rposition(|m| m.role == "user").unwrap_or(0);
    // A late tool result can belong to a thread rooted before a newer user row.
    let latest_start = rows
        .last()
        .and_then(|row| row.thread_id.as_deref())
        .and_then(|id| {
            rows[..last_user]
                .iter()
                .position(|row| row.thread_id.as_deref() == Some(id))
        })
        .unwrap_or(last_user);
    let latest = &rows[latest_start..];
    let largest = [
        rows.len(),
        turns.as_ref().map_or(0, Vec::len),
        threads.as_ref().map_or(0, Vec::len),
    ]
    .into_iter()
    .max()
    .unwrap_or(0);
    let mut divisor = 2;
    loop {
        let preview = Preview {
            fixed: &result,
            messages: messages.as_deref().map(|rows| {
                let mut page = WholeRows::window(rows, divisor, latest.len());
                page.recovery = message_range(
                    &rows[page.head.len()..rows.len() - page.tail.len()],
                    &result.cursor,
                );
                page
            }),
            turns: turns.as_deref().map(|r| WholeRows::window(r, divisor, 0)),
            threads: threads.as_deref().map(|r| WholeRows::window(r, divisor, 0)),
        };
        if let Some(text) = bounded_hydrate_json(&RpcResponse::success(id, preview))? {
            return Ok(text);
        }
        if divisor > largest {
            break;
        }
        divisor = divisor.saturating_mul(2);
    }

    // Preserve the complete-or-error contract for authoritative sections such as Changes.
    if bounded_hydrate_json(&RpcResponse::success(id, &result))?.is_none() {
        return Err(hydrate_budget_error());
    }
    let cursor = message_range(latest, &result.cursor).ok_or_else(hydrate_budget_error)?;
    Err(RpcError::new(app_ui_codec::FRAME_TOO_LARGE, "Latest transcript rows require chunked reading")
        .with_data(json!({"kind":"hydrate_message_content_required","truncated":true,
                          "method":octos_ui_protocol::ui_protocol::methods::SESSION_HYDRATE,"message_cursor":cursor})))
}

fn hydrate_message_chunk(
    rows: &[octos_core::Message],
    cursor: &HydrateMessageCursor,
) -> Result<HydrateMessageChunk, RpcError> {
    if cursor.seq > cursor.through_seq
        || rows.get(cursor.through_seq).map(|m| m.timestamp) != Some(cursor.through_persisted_at)
    {
        return Err(
            RpcError::invalid_params("Transcript range has changed; hydrate again")
                .with_data(json!({"kind":"stale_message_cursor"})),
        );
    }
    let row = &rows[cursor.seq];
    if row.thread_id.as_ref().map_or(0, String::len)
        + row.tool_call_id.as_ref().map_or(0, String::len)
        > MAX_TEXT_FRAME_BYTES
    {
        return Err(hydrate_budget_error());
    }
    // Project BEFORE slicing (#3498): a >64KiB media JSON row sliced raw
    // would no longer parse and would leak the model-routing fields. The
    // shared positional resolver names the row from the full transcript, so
    // every chunk — first and continuations — carries projected content,
    // and chunk cursors stay coherent because they always address the
    // projected bytes.
    let names = octos_core::transcript_projection::resolve_tool_names_positionally(rows);
    let projected;
    let content: &str = if row.role == octos_core::MessageRole::Tool {
        projected = octos_core::transcript_projection::strip_model_internal_media_fields(
            names[cursor.seq],
            &row.content,
        );
        &projected
    } else {
        &row.content
    };
    let remaining = content
        .get(cursor.offset..)
        .ok_or_else(|| RpcError::invalid_params("Invalid message byte offset"))?;
    // At most 6 JSON bytes per input byte, even for control-heavy output.
    let mut size = remaining.len().min(64 * 1024);
    while !remaining.is_char_boundary(size) {
        size -= 1;
    }
    let next = if size < remaining.len() {
        Some(HydrateMessageCursor {
            offset: cursor.offset + size,
            ..cursor.clone()
        })
    } else if cursor.seq < cursor.through_seq {
        Some(HydrateMessageCursor {
            seq: cursor.seq + 1,
            offset: 0,
            ..cursor.clone()
        })
    } else {
        None
    };
    Ok(HydrateMessageChunk {
        row: HydratedMessage {
            seq: cursor.seq as u64,
            persisted_at: row.timestamp,
            role: row.role.as_str().to_owned(),
            thread_id: row.thread_id.clone(),
            tool_call_id: row.tool_call_id.clone(),
            content: remaining[..size].to_owned(),
            ..Default::default()
        },
        offset: cursor.offset,
        next,
    })
}

fn deliver_message_chunk(
    ws: &WsConnection,
    id: String,
    session_id: &SessionKey,
    cursor: &HydrateMessageCursor,
    chunk: Result<HydrateMessageChunk, RpcError>,
) {
    #[derive(Serialize)]
    struct Page<'a> {
        session_id: &'a SessionKey,
        cursor: &'a UiCursor,
        message_chunk: &'a HydrateMessageChunk,
    }
    let frame = chunk.and_then(|mut chunk| {
        loop {
            let page = Page {
                session_id,
                cursor: &cursor.snapshot,
                message_chunk: &chunk,
            };
            if let Some(text) = bounded_hydrate_json(&RpcResponse::success(&id, page))? {
                return Ok(text);
            }
            // Leave room for first-page metadata and keep at least one code point
            // so subsequent reads always advance.
            let body = &mut chunk.row.content;
            let mut size = body.len() / 2;
            while !body.is_char_boundary(size) {
                size -= 1;
            }
            let first = body.chars().next().map_or(0, char::len_utf8);
            size = size.max(first);
            if size == body.len() {
                return Err(hydrate_budget_error());
            }
            body.truncate(size);
            chunk.next = Some(HydrateMessageCursor {
                offset: cursor.offset + size,
                ..cursor.clone()
            });
        }
    });
    deliver_hydrate_frame(ws, id, frame);
}
