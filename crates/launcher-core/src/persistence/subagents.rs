//! The child log outlives both the live registry and the event replay journal.
//! Store metadata separately so opening history never materializes the logs.
use super::*;
use crate::model::{BackgroundWorkItem, BackgroundWorkStatus};
use launcher_protocol::{ResponsePayload, SubagentRecord};

const ROSTER_PAGE: usize = 24;
const OUTPUT_PAGE: usize = 32 * 1024;

/// Snapshots replace the log only when the provider supplied output. A
/// metadata-only status change must never substitute a bounded live tail.
pub(crate) enum ChildChange {
    Upsert(Box<BackgroundWorkItem>),
    Append { provider_id: String, text: String },
}

/// A status-only frame may arrive after the child left the reconnect cache.
/// Apply the same merge to the cache and the durable record. Controls and
/// status always come from the new frame, even when a control is revoked.
pub(crate) fn merge_metadata(item: &mut BackgroundWorkItem, old: &mut BackgroundWorkItem) {
    if item.title.is_empty() || item.title == tr!("background.subagent") {
        item.title = std::mem::take(&mut old.title);
    }
    item.started_at_ms = item.started_at_ms.min(old.started_at_ms);
    item.background |= old.background;
    macro_rules! keep {
        ($($field:ident),*) => {$(
            if item.$field.is_none() { item.$field = old.$field.take(); }
        )*};
    }
    keep!(
        command,
        detail,
        role,
        model,
        parent_id,
        origin_activity_id,
        cwd
    );
}

impl StateStore {
    pub(crate) fn write_subagents(
        &self,
        session_id: Uuid,
        runtime_id: Uuid,
        generation: Uuid,
        changes: Vec<ChildChange>,
    ) -> io::Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let session = session_id.to_string();
        let runtime = runtime_id.to_string();
        let generation = generation.to_string();
        self.with_db(|db| {
            let tx = db.unchecked_transaction().map_err(to_io_error)?;
            for change in changes {
                let (record, offset, output) = match change {
                    ChildChange::Upsert(mut item) => {
                        let output = item.output.take();
                        item.control_id = None;
                        item.can_stop = false;
                        let previous: Option<String> = tx
                            .prepare_cached(
                                "SELECT metadata FROM subagent_history
                                 WHERE session_id=?1 AND generation=?2 AND provider_id=?3",
                            ).map_err(to_io_error)?
                            .query_row(params![session, generation, item.key.provider_id], |r| r.get(0))
                            .optional().map_err(to_io_error)?;
                        if let Some(previous) = previous {
                            let mut old: BackgroundWorkItem = serde_json::from_str(&previous).map_err(to_io_error)?;
                            merge_metadata(&mut item, &mut old);
                            if output.is_none() {
                                item.output_truncated = old.output_truncated;
                            }
                        }
                        let metadata = serde_json::to_string(&item).map_err(to_io_error)?;
                        let id: u64 = tx
                            .prepare_cached(
                                "INSERT INTO subagent_history(session_id,runtime_id,generation,provider_id,turn_id,metadata)
                                 VALUES(?1,?2,?3,?4,(SELECT active_turn_id FROM session_heads WHERE session_id=?1),?5)
                                 ON CONFLICT(session_id,generation,provider_id) DO UPDATE SET metadata=excluded.metadata
                                 RETURNING id",
                            ).map_err(to_io_error)?
                            .query_row(
                                params![session, runtime, generation, item.key.provider_id, metadata],
                                |r| r.get(0),
                            ).map_err(to_io_error)?;
                        let Some(output) = output else { continue };
                        tx.execute("DELETE FROM subagent_output WHERE record_id=?1", [id])
                            .map_err(to_io_error)?;
                        (id, 0, output)
                    }
                    ChildChange::Append { provider_id, text } => {
                        let row: Option<(u64, u64)> = tx.prepare_cached(
                            "SELECT id, output_bytes FROM subagent_history
                             WHERE session_id=?1 AND generation=?2 AND provider_id=?3",
                        ).map_err(to_io_error)?.query_row(params![session, generation, provider_id],
                            |r| Ok((r.get(0)?, r.get(1)?))).optional().map_err(to_io_error)?;
                        // Unknown child ids cannot create new transcript entries.
                        let Some((id, offset)) = row else { continue };
                        (id, offset, text)
                    }
                };
                let mut insert = tx.prepare_cached(
                    "INSERT INTO subagent_output(record_id,start_byte,content) VALUES(?1,?2,?3)",
                ).map_err(to_io_error)?;
                let mut written = 0;
                while written < output.len() {
                    let end = output.floor_char_boundary(written + OUTPUT_PAGE);
                    insert.execute(params![record, offset + written as u64, &output[written..end]])
                        .map_err(to_io_error)?;
                    written = end;
                }
                tx.prepare_cached("UPDATE subagent_history SET output_bytes=?1 WHERE id=?2")
                    .map_err(to_io_error)?.execute(params![offset + written as u64, record])
                    .map_err(to_io_error)?;
            }
            tx.commit().map_err(to_io_error)
        })
    }

    pub(crate) fn list_subagents(
        &self,
        session_id: Uuid,
        before: Option<u64>,
        active_generation: Option<Uuid>,
    ) -> io::Result<ResponsePayload> {
        self.with_db(|db| {
            let mut query = db
                .prepare_cached(
                    "SELECT id, runtime_id, generation, metadata, output_bytes
                 FROM subagent_history WHERE session_id=?1 AND id<?2 ORDER BY id DESC LIMIT ?3",
                )
                .map_err(to_io_error)?;
            let mut rows = query
                .query(params![
                    session_id.to_string(),
                    before.unwrap_or(i64::MAX as u64),
                    ROSTER_PAGE + 1
                ])
                .map_err(to_io_error)?;
            let mut entries = Vec::with_capacity(ROSTER_PAGE);
            let mut next_before = None;
            let active = active_generation.map(|id| id.to_string());
            while let Some(row) = rows.next().map_err(to_io_error)? {
                if entries.len() == ROSTER_PAGE {
                    next_before = entries.last().map(|record: &SubagentRecord| record.id);
                    break;
                }
                let metadata: String = row.get(3).map_err(to_io_error)?;
                let mut item: BackgroundWorkItem =
                    serde_json::from_str(&metadata).map_err(to_io_error)?;
                // A crash or a closed runtime can leave the last observation
                // live. Never claim that a recovered child is still running.
                if item.status.is_live()
                    && active.as_ref() != Some(&row.get::<_, String>(2).map_err(to_io_error)?)
                {
                    item.status = BackgroundWorkStatus::Lost;
                }
                entries.push(SubagentRecord {
                    id: row.get(0).map_err(to_io_error)?,
                    runtime_id: Uuid::parse_str(&row.get::<_, String>(1).map_err(to_io_error)?)
                        .map_err(to_io_error)?,
                    item,
                    output_bytes: row.get(4).map_err(to_io_error)?,
                });
            }
            Ok(ResponsePayload::SubagentHistory {
                entries,
                next_before,
            })
        })
    }

    pub(crate) fn read_subagent_output(
        &self,
        session_id: Uuid,
        id: u64,
        offset: u64,
    ) -> io::Result<ResponsePayload> {
        self.with_db(|db| {
            let total_bytes: u64 = db
                .query_row(
                    "SELECT output_bytes FROM subagent_history WHERE session_id=?1 AND id=?2",
                    params![session_id.to_string(), id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(to_io_error)?
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "subagent record not found"))?;
            let invalid_offset = || io::Error::new(io::ErrorKind::InvalidInput, "invalid subagent output offset");
            let corrupt = || io::Error::new(io::ErrorKind::InvalidData, "missing or inconsistent subagent output");
            if offset > total_bytes {
                return Err(invalid_offset());
            }
            // Seek to the containing chunk. A page can span many small
            // deltas and a UTF-8 character may straddle the page budget.
            let mut query = db.prepare_cached(
                "SELECT start_byte,content FROM subagent_output WHERE record_id=?1 AND start_byte >=
                  (SELECT max(start_byte) FROM subagent_output WHERE record_id=?1 AND start_byte<=?2)
                  ORDER BY start_byte",
            ).map_err(to_io_error)?;
            let mut rows = query.query(params![id, offset]).map_err(to_io_error)?;
            let mut text = String::with_capacity(OUTPUT_PAGE);
            let mut end = offset;
            while end < total_bytes && text.len() < OUTPUT_PAGE {
                let row = rows.next().map_err(to_io_error)?.ok_or_else(corrupt)?;
                let start: u64 = row.get(0).map_err(to_io_error)?;
                let chunk: String = row.get(1).map_err(to_io_error)?;
                // Only the first chunk can start before the requested byte.
                // Never silently shift later bytes over a missing chunk.
                if start > end || (!text.is_empty() && start != end) ||
                    end - start >= chunk.len() as u64 || chunk.len() as u64 > total_bytes - start {
                    return Err(corrupt());
                }
                let suffix = chunk.get((end - start) as usize..).ok_or_else(invalid_offset)?;
                let take = suffix.floor_char_boundary(OUTPUT_PAGE - text.len());
                text.push_str(&suffix[..take]);
                end += take as u64;
                if take < suffix.len() {
                    break;
                }
            }
            Ok(ResponsePayload::SubagentOutput {
                text,
                next_offset: (end < total_bytes).then_some(end),
                total_bytes,
            })
        })
    }
}

/// Keep deletion and explicit history edits atomic with the parent session.
/// A catalog skeleton or normal streaming update never prunes children.
pub(super) fn prune(db: &Connection, session: Uuid, keep: Option<&AgentSession>) -> io::Result<()> {
    let session = session.to_string();
    let turns = keep
        .map(|s| serde_json::to_string(&s.turns.iter().map(|turn| turn.id).collect::<Vec<_>>()))
        .transpose()
        .map_err(to_io_error)?;
    let predicate = "session_id=?1 AND (?2 IS NULL OR
        (turn_id IS NOT NULL AND turn_id NOT IN (SELECT value FROM json_each(?2))))";
    db.execute(
        &format!(
            "DELETE FROM subagent_output WHERE record_id IN
        (SELECT id FROM subagent_history WHERE {predicate})"
        ),
        params![session, turns],
    )
    .map_err(to_io_error)?;
    db.execute(
        &format!("DELETE FROM subagent_history WHERE {predicate}"),
        params![session, turns],
    )
    .map_err(to_io_error)?;
    Ok(())
}
