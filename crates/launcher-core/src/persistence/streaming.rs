//! An existing assistant text run only advances the cursor and timestamp in
//! session_details. Put them first, padded with JSON whitespace. SQLite's
//! incremental I/O supports TEXT as well as BLOB, so old readers, recovery,
//! queue queries and attachment sweeps still see a complete JSON document.
use super::*;
use crate::model::{DriverEvent, RuntimeEventCursor, SessionStatus};
use std::io::Write as _;

// Two UUIDs and two u64s at their maximum decimal widths fit in 192 bytes.
// If the cursor format grows, keep using ordinary full writes.
const HEADER_BYTES: usize = 192;

pub(super) fn header(session: &AgentSession) -> Option<[u8; HEADER_BYTES]> {
    let mut bytes = [b' '; HEADER_BYTES];
    let mut out = &mut bytes[..];
    out.write_all(br#"{"runtime_event_cursor":"#).ok()?;
    serde_json::to_writer(&mut out, &session.runtime_event_cursor?).ok()?;
    write!(out, r#","updated_at":{},"#, session.updated_at).ok()?;
    Some(bytes)
}

pub(super) struct TextAppend<'a> {
    pub session_id: Uuid,
    cursor: RuntimeEventCursor,
    before: [u8; HEADER_BYTES],
    message_id: Uuid,
    position: usize,
    fingerprint: u64,
    length: usize,
    delta: &'a str,
}

impl<'a> TextAppend<'a> {
    /// Mirror the existing-tail branch of the daemon's TextDelta reducer.
    /// The first text after reasoning may also settle a transcript activity.
    pub(super) fn capture(
        session: &AgentSession,
        change: &journal::Change,
        events: &'a [DriverEvent],
    ) -> Option<Self> {
        let [DriverEvent::TextDelta(delta)] = events else {
            return None;
        };
        let message = session.messages.last()?;
        if change.kind != "provider"
            || change.terminal
            || change.operation.is_some()
            || session.status != SessionStatus::Working
            || message.role != MessageRole::Assistant
            || !message.streaming
            || message.turn_id != Some(session.active_turn_id()?)
            || session
                .transcript_blocks
                .last()
                .and_then(|b| b.activities.last())
                .is_some_and(|a| a.reasoning.is_some() && !a.complete)
        {
            return None;
        }
        let position = session.messages.len() - 1;
        Some(Self {
            session_id: session.id,
            cursor: session.runtime_event_cursor?,
            before: header(session)?,
            message_id: message.id,
            position,
            fingerprint: message_fingerprint(message, position),
            length: message.content.len(),
            delta,
        })
    }

    /// A miss, including a pre-upgrade document or a cold message index,
    /// uses the full projection writer. Errors must roll the whole batch back.
    pub(super) fn try_write(
        &self,
        tx: &rusqlite::Transaction<'_>,
        session: &AgentSession,
        cache: &HashMap<Uuid, u64>,
    ) -> io::Result<Option<(Uuid, u64)>> {
        let (Some(message), Some(cursor), Some(after)) = (
            session.messages.last(),
            session.runtime_event_cursor,
            header(session),
        ) else {
            return Ok(None);
        };
        if session.status != SessionStatus::Working
            || message.role != MessageRole::Assistant
            || !message.streaming
            || message.turn_id.is_none()
            || message.turn_id != session.active_turn_id()
            || cache.len() != self.position + 1
            || cache.get(&self.message_id) != Some(&self.fingerprint)
            || session.messages.len() != cache.len()
            || message.id != self.message_id
            || message.content.len() != self.length + self.delta.len()
            || !message.content.ends_with(self.delta)
            || cursor.runtime_id != self.cursor.runtime_id
            || cursor.epoch != self.cursor.epoch
            || Some(cursor.sequence) != self.cursor.sequence.checked_add(1)
        {
            return Ok(None);
        }

        let key = session.id.to_string();
        let rowid = tx
            .query_row(
                "SELECT rowid FROM session_details WHERE session_id=?1",
                [&key],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(to_io_error)?;
        let Some(rowid) = rowid else {
            return Ok(None);
        };
        // Indexed columns, for example, cannot be opened for incremental
        // writes. At this point no detail bytes have been changed, so an
        // unsupported layout can still use the ordinary SQL writer.
        let Ok(mut detail) =
            tx.blob_open(rusqlite::MAIN_DB, "session_details", "data", rowid, false)
        else {
            return Ok(None);
        };
        if detail.len() <= HEADER_BYTES {
            return Ok(None);
        }
        let mut stored = [0; HEADER_BYTES];
        detail.read_at_exact(&mut stored, 0).map_err(to_io_error)?;
        if stored != self.before {
            return Ok(None);
        }
        detail.write_at(&after, 0).map_err(to_io_error)?;
        detail.close().map_err(to_io_error)?;
        write_message(tx, &key, self.position, message)?;
        Ok(Some((
            message.id,
            message_fingerprint(message, self.position),
        )))
    }
}
