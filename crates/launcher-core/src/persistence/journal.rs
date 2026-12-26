//! Session revisions are database-local and monotonic across transport epochs.
//! Projection rows, normalized event batches and accepted operations share the
//! same SQLite transaction. The operation digest outlives replay compaction.
use super::*;
use crate::{Command, ResponsePayload};
use sha2::{Digest, Sha256};

#[derive(Default)]
pub(crate) struct Head {
    pub revision: u64,
    pub sequence: u64,
    pub earliest: u64,
    pub daemon: bool,
    pub explicit_edit: bool,
    pub explicit_queue: bool,
    pub deleted: bool,
    active: Option<String>,
    queued: usize,
}

impl Head {
    pub fn response(&self) -> ResponsePayload {
        ResponsePayload::SessionHead {
            revision: self.revision,
            last_committed_seq: self.sequence,
            earliest_seq: self.earliest,
            deleted: self.deleted,
        }
    }
}

pub(super) fn head(db: &Connection, session_id: Uuid) -> io::Result<Head> {
    // Include legacy history edits when protecting a stored session from
    // stale client projections after an upgrade.
    db.query_row(
        "SELECT revision,last_committed_seq,earliest_seq,write_mode,deleted_revision IS NOT NULL,active_turn_id,queue_length,
                coalesce((SELECT CASE WHEN e.kind='snapshot' AND json_extract(e.payload,'$.queueEdited')=1 THEN 2 ELSE 1 END
                    FROM session_events e WHERE e.session_id=h.session_id
                    AND e.seq=h.last_committed_seq AND e.kind IN ('snapshot','fork','rewind')),0)
         FROM session_heads h WHERE session_id=?1",
        [session_id.to_string()],
        |row| {
            Ok(Head {
                revision: row.get(0)?,
                sequence: row.get(1)?,
                earliest: row.get(2)?,
                daemon: row.get::<_, String>(3)? == "daemon",
                deleted: row.get(4)?,
                active: row.get(5)?,
                queued: row.get(6)?,
                explicit_edit:row.get::<_,u8>(7)?!=0,
                explicit_queue:row.get::<_,u8>(7)?==2,
            })
        },
    )
    .optional()
    .map_err(to_io_error)
    .map(Option::unwrap_or_default)
}

// Stream the wire representation into the digest. A large version-checked
// edit already owns its transcript and does not need a second encoded copy.
struct DigestWriter(Sha256);
impl io::Write for DigestWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) struct Operation {
    pub id: Uuid,
    pub session_id: Uuid,
    pub turn_id: Option<Uuid>,
    digest: String,
    kind: &'static str,
}

impl Operation {
    /// Old clients use fire-and-forget approval responses. Their request
    /// identity is the provider challenge within this particular runtime.
    pub fn control_id(runtime_id: Uuid, command: &Command) -> Uuid {
        let identity = match command {
            Command::Respond { request_id, .. } | Command::RespondUserInput { request_id, .. } => {
                request_id
            }
            _ => return Uuid::nil(),
        };
        let mut hash = Sha256::new();
        hash.update(runtime_id.as_bytes());
        hash.update(command.operation_name().as_bytes());
        hash.update(identity.as_bytes());
        let digest = hash.finalize();
        Uuid::from_slice(&digest[..16]).expect("16 bytes")
    }

    pub fn new(id: Uuid, session_id: Uuid, command: &Command) -> io::Result<Self> {
        let turn_id = match command {
            Command::Prompt { turn_id, .. } => *turn_id,
            _ => None,
        };
        let id = if id.is_nil() {
            match command {
                Command::Prompt { message_id, .. } => {
                    turn_id.or(*message_id).unwrap_or_else(Uuid::new_v4)
                }
                _ => Uuid::new_v4(),
            }
        } else {
            id
        };
        let mut writer = DigestWriter(Sha256::new());
        serde_json::to_writer(&mut writer, &(session_id, command)).map_err(to_io_error)?;
        let digest = writer.0.finalize();
        let kind = match command {
            Command::Prompt { .. } => "prompt",
            Command::CommitSession { .. } => "commit",
            _ => command.operation_name(),
        };
        Ok(Self {
            id,
            session_id,
            turn_id,
            digest: format!("{digest:x}"),
            kind,
        })
    }

    /// The checkout belongs to a task, not an individual socket or an RPC
    /// attempt. Bind the project in the digest so a stale move cannot reuse it.
    pub(crate) fn task_workspace(session_id: Uuid, project_id: Uuid) -> Self {
        let mut digest = Sha256::new();
        digest.update(b"launcher:task-workspace:");
        digest.update(session_id.as_bytes());
        let id = digest.clone().finalize();
        digest.update(project_id.as_bytes());
        Self {
            id: Uuid::from_slice(&id[..16]).expect("16 bytes"),
            session_id,
            turn_id: None,
            digest: format!("{:x}", digest.finalize()),
            kind: "taskWorkspace",
        }
    }

    /// A queue entry keeps its own identity even when two prompts have
    /// identical content. Domain-separate this internal key from a provider
    /// submission, which may use the message UUID as its operation ID.
    fn queue_removal(session_id: Uuid, message: Uuid) -> Self {
        let mut digest = Sha256::new();
        digest.update(b"launcher:queue-removed:");
        digest.update(session_id.as_bytes());
        digest.update(message.as_bytes());
        let digest = digest.finalize();
        Self {
            id: Uuid::from_slice(&digest[..16]).expect("16 bytes"),
            session_id,
            turn_id: None,
            digest: format!("{digest:x}"),
            kind: "queueRemoved",
        }
    }

    fn insert(
        &self,
        db: &Connection,
        expected: u64,
        phase: &str,
        result: Option<&str>,
        revision: Option<u64>,
    ) -> io::Result<()> {
        db.execute("INSERT INTO operations(instance_id,operation_id,session_id,turn_id,request_digest,expected_revision,kind,phase,result,committed_revision,created_at)
                    VALUES((SELECT instance_id FROM session_authority_metadata WHERE singleton=1),?1,?2,?3,?4,?5,?6,?7,?8,?9,unixepoch())",
            params![self.id.to_string(), self.session_id.to_string(),self.turn_id.map(|t| t.to_string()), self.digest, expected, self.kind, phase, result, revision]).map_err(to_io_error)?;
        Ok(())
    }
}

pub(crate) struct Change<'a> {
    pub session_id: Uuid,
    pub expected: Option<u64>,
    pub payload: &'a str,
    pub kind: &'static str,
    pub operation: Option<&'a Operation>,
    pub terminal: bool,
}

/// Compare against the pre-transaction row. This works for cold skeletons,
/// queue cancellation, client drains and a daemon taking over an offline
/// queue. The marker commits with the removal and outlives journal pruning.
pub(super) fn record_queue_removals(db: &Connection, session: &AgentSession) -> io::Result<()> {
    let mut statement = db
        .prepare_cached(
            "SELECT h.revision, json_extract(q.value, '$.id')
         FROM session_heads h JOIN session_details d ON h.session_id=d.session_id
         CROSS JOIN json_each(d.data,'$.queued_messages') q
         WHERE h.session_id=?1 AND h.queue_length>0",
        )
        .map_err(to_io_error)?;
    let previous = statement
        .query_map([session.id.to_string()], |row| {
            Ok((row.get::<_, u64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(to_io_error)?;
    for entry in previous {
        let (revision, id) = entry.map_err(to_io_error)?;
        let id = Uuid::parse_str(&id).map_err(to_io_error)?;
        if !session.queued_messages.iter().any(|q| q.id == id) {
            Operation::queue_removal(session.id, id).insert(
                db,
                revision,
                "retired",
                None,
                Some(revision + 1),
            )?;
        }
    }
    Ok(())
}

/// A session's replay sequence counts durable batches, not individual wire
/// frames. The payload contains the exact runtime cursor covered by the batch.
pub(super) fn record(
    db: &Connection,
    id: Uuid,
    session: Option<&AgentSession>,
    change: Option<&Change>,
) -> io::Result<()> {
    let old = head(db, id)?;
    if old.deleted {
        if session.is_none() {
            return Ok(());
        }
        return Err(io::Error::other("the task was deleted"));
    }
    if let Some(expected) = change.and_then(|c| c.expected)
        && expected != old.revision
    {
        return Err(io::Error::other(format!(
            "session revision conflict: current revision {}; hydrate session before retry",
            old.revision
        )));
    }
    let key = id.to_string();
    let (active, queued) = match session {
        Some(s) if !s.detail_loaded => (old.active, old.queued),
        Some(s) => (
            s.active_turn_id().map(|v| v.to_string()),
            s.queued_messages.len(),
        ),
        None => (None, 0),
    };
    let turn = session
        .and_then(|s| s.turns.last())
        .map(|t| t.id.to_string());
    let message = session
        .and_then(|s| s.messages.last())
        .map(|m| m.id.to_string());
    let revision = old.revision + 1;
    let sequence = old.sequence + 1;
    let deleted = session.is_none();
    let kind = change.map_or(if deleted { "delete" } else { "projection" }, |c| c.kind);
    let payload = change.map_or("{}", |c| c.payload);
    // Very large tool results already live in the materialized projection.
    // Force snapshot reconciliation instead of retaining duplicate blobs.
    let compact = payload.len() > 256 * 1024;
    let payload = if compact {
        r#"{"snapshotRequired":true}"#
    } else {
        payload
    };
    let mode = if old.daemon || change.is_some() || deleted {
        "daemon"
    } else {
        "legacy"
    };
    db.execute(
        "INSERT INTO session_events(session_id,seq,kind,turn_id,message_id,payload,created_at)
        VALUES(?1,?2,?3,?4,?5,?6,unixepoch())",
        params![key, sequence, kind, turn, message, payload],
    )
    .map_err(to_io_error)?;
    // Keep a short replay tail. The current projection is always a complete
    // snapshot. Deleted transcripts leave no stale payload in this journal.
    let floor = if deleted || compact {
        sequence
    } else {
        sequence.saturating_sub(255).max(1).max(old.earliest)
    };
    db.execute(
        "DELETE FROM session_events WHERE session_id=?1 AND seq<?2",
        params![key, floor],
    )
    .map_err(to_io_error)?;
    db.execute("INSERT INTO session_heads(session_id,revision,last_committed_seq,earliest_seq,write_mode,active_turn_id,deleted_revision,queue_length)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
        ON CONFLICT(session_id) DO UPDATE SET revision=excluded.revision,last_committed_seq=excluded.last_committed_seq,
        earliest_seq=excluded.earliest_seq,write_mode=excluded.write_mode,active_turn_id=excluded.active_turn_id,
        deleted_revision=excluded.deleted_revision,queue_length=excluded.queue_length",
        params![key,revision,sequence,floor,mode,active,deleted.then_some(revision),queued]).map_err(to_io_error)?;
    if let Some(operation) = change.and_then(|c| c.operation) {
        if kind == "fork" {
            // A provider request has already crossed the external boundary.
            // Its result, new catalog rows and durable replay head must all
            // commit before a successful response.
            let session = session
                .ok_or_else(|| io::Error::other("history operation missing its projection"))?
                .clone();
            let reply = ResponsePayload::SessionForked { session };
            let result = serde_json::to_string(&reply).map_err(to_io_error)?;
            let updated=db.execute(
                "UPDATE operations SET phase='completed',result=?1,committed_revision=?2
                 WHERE instance_id=(SELECT instance_id FROM session_authority_metadata WHERE singleton=1)
                 AND operation_id=?3 AND request_digest=?4 AND phase='pending'",
                params![result,revision,operation.id.to_string(),operation.digest],
            ).map_err(to_io_error)?;
            if updated != 1 {
                return Err(io::Error::other("history operation has no pending intent"));
            }
        } else {
            let (phase, result) = if operation.kind == "prompt" {
                ("accepted", ResponsePayload::Ack)
            } else {
                ("committed", head(db, id)?.response())
            };
            operation.insert(
                db,
                old.revision,
                phase,
                Some(&serde_json::to_string(&result).map_err(to_io_error)?),
                Some(revision),
            )?;
        }
    }
    if let Some(terminal) = change.filter(|c| c.terminal) {
        let phase = if terminal.kind == "interrupted" {
            "needsReview"
        } else {
            "completed"
        };
        db.execute("UPDATE operations SET phase=?4,committed_revision=?3 WHERE session_id=?1 AND turn_id=?2 AND phase IN ('accepted','dispatched')",params![key,turn,revision,phase]).map_err(to_io_error)?;
    }
    if deleted {
        db.execute(
            "UPDATE operations SET result=NULL,phase=CASE WHEN phase IN ('pending','accepted','dispatched') THEN 'needsReview' ELSE phase END WHERE session_id=?1",
            [key],
        )
        .map_err(to_io_error)?;
        // A fork operation belongs to its source, but its response contains
        // the child transcript. Deleting the child also retires that copy.
        db.execute(
            "UPDATE operations SET result=NULL WHERE kind='ForkSessionFromResponse'
                AND phase='completed' AND CASE WHEN json_valid(result)
                    THEN json_extract(result,'$.session.id') END=?1",
            [id.to_string()],
        )
        .map_err(to_io_error)?;
    }
    Ok(())
}

impl StateStore {
    fn with_storage<T>(&self, run: impl FnOnce(&mut Storage) -> io::Result<T>) -> io::Result<T> {
        let mut guard = self.storage.lock();
        run(guard
            .as_mut()
            .ok_or_else(|| io::Error::other("task database unavailable"))?)
    }

    pub(super) fn with_db<T>(
        &self,
        read: impl FnOnce(&Connection) -> io::Result<T>,
    ) -> io::Result<T> {
        self.with_storage(|storage| read(&storage.connection))
    }

    pub(crate) fn session_head(&self, id: Uuid) -> io::Result<Head> {
        self.with_db(|db| head(db, id))
    }

    /// Reuse the identity created by migration 0004 for the operation journal.
    /// A missing/corrupt row must never silently turn a known store into a new one.
    pub(crate) fn store_id(&self) -> io::Result<Uuid> {
        self.with_db(|db| {
            let id: String = db
                .query_row(
                    "SELECT instance_id FROM session_authority_metadata WHERE singleton=1",
                    [],
                    |row| row.get(0),
                )
                .map_err(to_io_error)?;
            Uuid::parse_str(&id)
                .ok()
                .filter(|id| !id.is_nil())
                .ok_or_else(|| io::Error::other("invalid task database identity"))
        })
    }

    /// Keep the client-supplied runtime identity single-use across process
    /// restarts. A retained marker has no transcript and never needs review.
    pub(crate) fn reserve_runtime(&self, session_id: Uuid, runtime_id: Uuid) -> io::Result<()> {
        let mut digest = Sha256::new();
        digest.update(b"launcher:runtime-generation:");
        digest.update(session_id.as_bytes());
        digest.update(runtime_id.as_bytes());
        let digest = digest.finalize();
        let marker = Operation {
            id: Uuid::from_slice(&digest[..16]).expect("16 bytes"),
            session_id,
            turn_id: None,
            digest: format!("{digest:x}"),
            kind: "runtimeGeneration",
        };
        self.with_db(|db| {
            let revision = head(db, session_id)?.revision;
            let used: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM operations WHERE
                 instance_id=(SELECT instance_id FROM session_authority_metadata WHERE singleton=1)
                 AND operation_id=?1)",
                    [marker.id.to_string()],
                    |row| row.get(0),
                )
                .map_err(to_io_error)?;
            if used {
                return Err(io::Error::other(
                    "this runtime generation has already been used",
                ));
            }
            marker.insert(db, revision, "retired", None, Some(revision))
        })
    }

    /// Older snapshots cannot restore an explicitly removed or dispatched
    /// entry. A client that wants to resubmit creates a new queue identity.
    pub(crate) fn discard_retired_queue(&self, session: &mut AgentSession) -> io::Result<bool> {
        if session.queued_messages.is_empty() {
            return Ok(false);
        }
        self.with_db(|db| {
            let mut statement=db.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM operations
                 WHERE instance_id=(SELECT instance_id FROM session_authority_metadata WHERE singleton=1)
                 AND operation_id=?1 AND kind='queueRemoved')"
            ).map_err(to_io_error)?;
            let mut retired=HashSet::new();
            for entry in &session.queued_messages {
                let key=Operation::queue_removal(session.id,entry.id).id;
                let removed:bool=statement.query_row([key.to_string()],|row|row.get(0)).map_err(to_io_error)?;
                if removed {retired.insert(entry.id);}
            }
            let before=session.queued_messages.len();
            let mut seen=HashSet::new();
            session.queued_messages.retain(|q|!retired.contains(&q.id) && seen.insert(q.id));
            Ok(before!=session.queued_messages.len())
        })
    }

    pub(crate) fn replay_operation(&self, op: &Operation) -> io::Result<Option<ResponsePayload>> {
        self.with_db(|db| {
            // Separate indexed lookups keep retries independent of the total
            // number of operations ever accepted by this database.
            let decode = |row:&rusqlite::Row<'_>| {
                Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,Option<String>>(2)?))
            };
            let mut prior = db.query_row(
                "SELECT request_digest,phase,result FROM operations
                 WHERE instance_id=(SELECT instance_id FROM session_authority_metadata WHERE singleton=1)
                 AND operation_id=?1",
                [op.id.to_string()],
                decode,
            ).optional().map_err(to_io_error)?;
            if prior.is_none() && op.kind=="prompt" && let Some(turn)=op.turn_id {
                prior = db.query_row(
                    "SELECT request_digest,phase,result FROM operations
                     WHERE session_id=?1 AND turn_id=?2 AND kind='prompt'",
                    params![op.session_id.to_string(),turn.to_string()],
                    decode,
                ).optional().map_err(to_io_error)?;
            }
            let Some((digest,phase,result)) = prior else {return Ok(None)};
            if digest!=op.digest {
                return Err(io::Error::other("operation ID or turn already used with different parameters"));
            }
            if matches!(phase.as_str(),"pending"|"needsReview") {
                return Err(io::Error::other("operation already recorded; reconcile its outcome before retrying"));
            }
            if phase=="reviewed" || result.is_none() {
                return Err(io::Error::other("operation was retired; it will not be dispatched again"));
            }
            serde_json::from_str(result.as_deref().unwrap()).map(Some).map_err(to_io_error)
        })
    }

    pub(crate) fn begin_external(&self, op: &Operation) -> io::Result<()> {
        self.with_storage(|storage| {
            let db = &storage.connection;
            // Legacy request adapters can allocate a fresh RPC ID when
            // retrying. A matching unresolved side effect is still ambiguous.
            let unresolved: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM operations WHERE session_id=?1
                 AND kind=?2 AND request_digest=?3 AND phase IN ('pending','needsReview'))",
                    params![op.session_id.to_string(), op.kind, op.digest],
                    |row| row.get(0),
                )
                .map_err(to_io_error)?;
            if unresolved && op.turn_id.is_none() {
                return Err(io::Error::other(
                    "matching external operation requires review before retrying",
                ));
            }
            op.insert(db, head(db, op.session_id)?.revision, "pending", None, None)?;
            // A failed cleanup of an earlier preflight rejection may have
            // used this ID without ever recording an intent.
            storage.failed_completions.remove(&op.id);
            Ok(())
        })
    }

    pub(crate) fn finish_external(
        &self,
        op: &Operation,
        result: Option<&ResponsePayload>,
    ) -> io::Result<()> {
        self.with_storage(|storage| {
            let db = &storage.connection;
            let persist = || -> io::Result<()> {
                let phase = match (result, op.turn_id) {
                    (None, _) => "needsReview",
                    (Some(_), Some(_)) => "dispatched",
                    (Some(_), None) => "completed",
                };
                let result = result.map(serde_json::to_string).transpose().map_err(to_io_error)?;
                db.execute(
                    "UPDATE operations SET phase=?2,result=coalesce(?3,result),committed_revision=?4
                     WHERE instance_id=(SELECT instance_id FROM session_authority_metadata WHERE singleton=1)
                     AND operation_id=?1 AND request_digest=?5",
                    params![op.id.to_string(),phase,result,head(db,op.session_id)?.revision,op.digest],
                ).map_err(to_io_error)?;
                Ok(())
            };
            persist().inspect_err(|_| {
                storage.failed_completions.insert(op.id, op.digest.clone());
            })
        })
    }

    /// A transient storage failure can strand an intent in 'pending' after
    /// the provider call returned. Only those calls may be reviewed without
    /// a restart. Never change an in-flight request or a committed result.
    fn with_review_db<T>(&self, run: impl FnOnce(&Connection) -> io::Result<T>) -> io::Result<T> {
        self.with_storage(|storage| {
            if !storage.failed_completions.is_empty() {
                let tx = storage.connection.transaction().map_err(to_io_error)?;
                for (id, digest) in &storage.failed_completions {
                    tx.execute(
                        "UPDATE operations SET phase='needsReview'
                         WHERE instance_id=(SELECT instance_id FROM session_authority_metadata WHERE singleton=1)
                         AND operation_id=?1 AND request_digest=?2 AND phase='pending'",
                        params![id.to_string(), digest],
                    ).map_err(to_io_error)?;
                }
                tx.commit().map_err(to_io_error)?;
                storage.failed_completions.clear();
            }
            run(&storage.connection)
        })
    }

    pub(crate) fn recover_operations(&self) -> io::Result<Vec<Uuid>> {
        self.with_db(|db| {
            db.execute("UPDATE operations SET phase='needsReview' WHERE phase IN ('pending','accepted','dispatched')",[]).map_err(to_io_error)?;
            let mut statement=db.prepare(
                "SELECT session_id FROM session_heads WHERE deleted_revision IS NULL AND active_turn_id IS NOT NULL
                 UNION SELECT s.id FROM sessions s JOIN session_heads h ON h.session_id=s.id
                 WHERE h.write_mode='legacy' AND s.status IN ('connecting','working','waiting','background')"
            ).map_err(to_io_error)?;
            statement.query_map([], |row|row.get::<_,String>(0)).map_err(to_io_error)?
                .map(|id|Uuid::parse_str(&id.map_err(to_io_error)?).map_err(to_io_error)).collect()
        })
    }

    pub(crate) fn review_operations(
        &self,
        session: Uuid,
    ) -> io::Result<Vec<launcher_protocol::OperationReview>> {
        self.with_review_db(|db| {
            let mut statement = db
                .prepare(
                    "SELECT session_id,operation_id,kind,phase,expected_revision FROM operations
                 WHERE phase IN ('pending','needsReview') AND (?1 IS NULL OR session_id=?1)
                 ORDER BY created_at,operation_id",
                )
                .map_err(to_io_error)?;
            statement
                .query_map([(!session.is_nil()).then(|| session.to_string())], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, u64>(4)?,
                    ))
                })
                .map_err(to_io_error)?
                .map(|row| {
                    let (sid, op, kind, phase, expected_revision) = row.map_err(to_io_error)?;
                    Ok(launcher_protocol::OperationReview {
                        session_id: Uuid::parse_str(&sid).map_err(to_io_error)?,
                        operation_id: Uuid::parse_str(&op).map_err(to_io_error)?,
                        kind,
                        phase,
                        expected_revision,
                    })
                })
                .collect()
        })
    }

    pub(crate) fn resolve_operation(
        &self,
        op: &Operation,
        operation: Uuid,
        expected: u64,
    ) -> io::Result<()> {
        self.with_review_db(|db| {
            let tx=db.unchecked_transaction().map_err(to_io_error)?;
            let current=head(&tx,op.session_id)?.revision;
            if current!=expected {
                return Err(io::Error::other(format!("session revision conflict: current revision {current}; hydrate session before retry")));
            }
            let rows=tx.execute(
                "UPDATE operations SET phase='reviewed', committed_revision=?3
                 WHERE instance_id=(SELECT instance_id FROM session_authority_metadata WHERE singleton=1)
                 AND operation_id=?1 AND session_id=?2 AND phase IN ('needsReview','reviewed')",
                params![operation.to_string(),op.session_id.to_string(),current],
            ).map_err(to_io_error)?;
            if rows!=1 {
                return Err(io::Error::other("operation is unknown or still in progress"));
            }
            let result=serde_json::to_string(&ResponsePayload::Ack).map_err(to_io_error)?;
            op.insert(&tx,current,"committed",Some(&result),Some(current))?;
            tx.commit().map_err(to_io_error)
        })
    }

    pub(crate) fn operation_blockers(&self) -> io::Result<(usize, usize)> {
        self.with_db(|db| {
            // Older versions could unwind a draft by removing its rows
            // without resetting the legacy head. There is no queue left to
            // drain in that case, and no session the user could cancel.
            db.query_row(
                "SELECT (SELECT COUNT(*) FROM operations WHERE phase IN ('pending','needsReview')),
            (SELECT coalesce(sum(queue_length),0) FROM session_heads h WHERE queue_length>0
             AND (write_mode!='legacy' OR EXISTS(SELECT 1 FROM sessions s WHERE s.id=h.session_id)))",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(to_io_error)
        })
    }
}
