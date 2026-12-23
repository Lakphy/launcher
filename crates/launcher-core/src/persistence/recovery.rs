//! The daemon is the only SQLite writer for a given data directory. Its
//! in-memory catalog must follow exactly the same commit boundary as SQLite.
use super::*;
use crate::model::QueuedMessage;

fn steer_receipts_since(db: &Connection) -> io::Result<u64> {
    // This was the first schema shipped with ID-bearing steer receipts. A
    // modern user can legitimately queue and steer the same text in one second.
    db.query_row(
        "SELECT applied_at FROM migrations WHERE tag='0005_subagent_history'",
        [],
        |row| row.get(0),
    )
    .map_err(to_io_error)
}

/// Before 0.5 the daemon recorded an accepted steer as another user message
/// with a fresh UUID. A concurrent projection could retain its old queue ID.
fn discard_delivered(
    queue: &mut Vec<QueuedMessage>,
    messages: &[Message],
    legacy_before: u64,
) -> bool {
    let queued: HashSet<_> = queue.iter().map(|q| q.id).collect();
    let legacy = queue.iter().any(|q| q.created_at < legacy_before);
    let mut delivered = HashSet::new();
    let mut prompted = HashSet::new();
    for message in messages {
        if message.role != MessageRole::User {
            continue;
        }
        let steer = legacy
            && message.created_at < legacy_before
            && message.turn_id.is_some_and(|id| !prompted.insert(id));
        if queued.contains(&message.id) {
            delivered.insert(message.id);
        } else if steer {
            // Some daemon echoes only stored the transport prompt. An empty
            // display string alone cannot identify an attachment-only prompt.
            let mut matches = queue.iter().filter(|q| {
                if q.created_at > message.created_at {
                    return false;
                }
                let presented = q.attachments == message.attachments
                    && q.visible_content() == message.visible_content()
                    && !q.visible_content().trim().is_empty();
                let raw = message.display_content.is_none()
                    && message.attachments.is_empty()
                    && q.content == message.content
                    && !q.content.trim().is_empty();
                presented || raw
            });
            // Without an ID we cannot choose between identical queued rows.
            if let Some(only) = matches.next()
                && matches.next().is_none()
            {
                delivered.insert(only.id);
            }
        }
    }
    queue.retain(|q| !delivered.contains(&q.id));
    !delivered.is_empty()
}

pub(super) fn repair_delivered_queue(
    db: &Connection,
    session: &mut AgentSession,
    daemon: bool,
) -> io::Result<()> {
    if discard_delivered(
        &mut session.queued_messages,
        &session.messages,
        steer_receipts_since(db)?,
    ) && daemon
    {
        // Retire the old IDs and advance the queue count in the same commit.
        // Do not rewrite message rows or change the session's recency.
        let tx = db.unchecked_transaction().map_err(to_io_error)?;
        journal::record_queue_removals(&tx, session)?;
        tx.execute(
            UPSERT_SESSION_DETAIL,
            params![session.id.to_string(), session_data(session)?],
        )
        .map_err(to_io_error)?;
        journal::record(&tx, session.id, Some(session), None)?;
        tx.commit().map_err(to_io_error)?;
    }
    Ok(())
}

/// On Unix a fork inherits the locked open file description until exec, even
/// for a close-on-exec descriptor. Closing only our descriptor would leave
/// the lease held by an unrelated child. Release it explicitly, after the
/// SQLite connection has dropped, only in the process that acquired it.
pub(super) struct WriterLease {
    pub(super) file: fs::File,
    owner: u32,
}

impl Drop for WriterLease {
    fn drop(&mut self) {
        if std::process::id() == self.owner {
            let _ = self.file.unlock();
        }
    }
}

impl StateStore {
    /// An offline client may be the only one still holding a pre-upgrade
    /// queue ID. There will be no removal marker for it. Use the committed
    /// messages when available, never a stale client's version of them.
    pub(crate) fn reconcile_incoming_queue(
        &self,
        incoming: &mut AgentSession,
        current: Option<&AgentSession>,
    ) -> io::Result<bool> {
        let retired = self.discard_retired_queue(incoming)?;
        let queue = &mut incoming.queued_messages;
        if queue.is_empty() || !incoming.detail_loaded {
            return Ok(retired);
        }
        let cutoff = self.with_db(steer_receipts_since)?;
        if !queue.iter().any(|q| q.created_at < cutoff) {
            return Ok(retired);
        }
        let history = current.map_or(&incoming.messages, |s| &s.messages);
        Ok(discard_delivered(queue, history, cutoff) || retired)
    }

    pub fn managed(path: PathBuf) -> Self {
        let mut store = Self::daemon(path);
        store.mode = DatabaseMode::ManagedInit;
        store
    }

    /// A managed worker may migrate an initialized Launcher database. Only
    /// instance initialization is allowed to create the original database.
    pub fn managed_existing(path: PathBuf) -> Self {
        let mut store = Self::daemon(path);
        store.mode = DatabaseMode::ManagedExisting;
        store
    }

    pub(super) fn open_existing(&self) -> io::Result<Connection> {
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let metadata = fs::symlink_metadata(&self.path)?;
        if !fs::symlink_metadata(parent)?.is_dir() || !metadata.is_file() || metadata.len() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "managed task database must be a nonempty regular file in the instance data directory",
            ));
        }
        // Resolve enclosing OS aliases (e.g. /var on macOS), never the leaf.
        // NOFOLLOW and omitting CREATE close the race between checking the
        // directory entry and opening it. Omit URI handling as well.
        let database = parent.canonicalize()?.join(
            self.path
                .file_name()
                .ok_or_else(|| io::Error::other("missing managed task database filename"))?,
        );
        self.acquire_writer()?;
        let connection = Connection::open_with_flags(
            database,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(to_io_error)?;
        // Validate before changing journal mode or applying any SQL.
        let known = check_migration_history(&connection)?;
        let initialized: bool = connection
            .query_row(
                "SELECT COUNT(*) = 4 FROM sqlite_schema WHERE type = 'table'
                     AND name IN ('projects', 'sessions', 'messages', 'session_details')",
                [],
                |row| row.get(0),
            )
            .map_err(to_io_error)?;
        if known == 0
            || !initialized
            || connection
                .is_readonly(rusqlite::MAIN_DB)
                .map_err(to_io_error)?
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected a writable, initialized Launcher database",
            ));
        }
        Ok(connection)
    }

    /// Never unlink this file. A second daemon must contend on the same inode
    /// throughout shutdown, including while a database backup is being moved.
    pub(super) fn acquire_writer(&self) -> io::Result<()> {
        if self.desktop_files {
            return Ok(());
        }
        let mut writer = self.writer.lock();
        if writer.is_none() {
            let mut options = fs::File::options();
            options.create(true).truncate(false).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW);
            }
            let file = options.open(self.path.with_added_extension("writer.lock"))?;
            file.try_lock().map_err(|error| match error {
                fs::TryLockError::WouldBlock => io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "another Launcher daemon owns this task database",
                ),
                fs::TryLockError::Error(error) => error,
            })?;
            *writer = Some(WriterLease {
                file,
                owner: std::process::id(),
            });
        }
        Ok(())
    }

    pub(crate) fn removed_session_ids(&self) -> io::Result<HashSet<Uuid>> {
        let guard = self.storage.lock();
        let storage = guard
            .as_ref()
            .ok_or_else(|| io::Error::other("task store is not open"))?;
        let mut statement = storage
            .connection
            .prepare("SELECT session_id FROM session_tombstones")
            .map_err(to_io_error)?;
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(to_io_error)?
            .map(|row| Uuid::parse_str(&row.map_err(to_io_error)?).map_err(to_io_error))
            .collect()
    }

    /// Export the untouched rows from before any repair as one JSON document
    /// per affected session. The caller owns the destination and its privacy.
    /// Raw detail and attachment strings can be restored byte-for-byte even
    /// when an earlier client stored malformed JSON.
    pub fn export_session_conflicts(&self, mut output: impl io::Write) -> io::Result<usize> {
        let connection = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(to_io_error)?;
        let mut statement = connection
            .prepare(
                "SELECT json_object(
                'session_id', session_id, 'archived_at', archived_at,
                'session', json(session), 'detail', detail, 'messages', json(messages)
             ) FROM session_conflicts ORDER BY session_id",
            )
            .map_err(to_io_error)?;
        let mut count = 0;
        for row in statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(to_io_error)?
        {
            writeln!(output, "{}", row.map_err(to_io_error)?)?;
            count += 1;
        }
        output.flush()?;
        Ok(count)
    }

    /// Reduce an event under the catalog lock. A clean persisted transcript
    /// already has an undo copy in SQLite. On error restore its old list row
    /// and lazily hydrate it again instead of copying every message per delta.
    pub(crate) fn apply_runtime(
        &self,
        state: &mut PersistedState,
        index: usize,
        change: &journal::Change,
        events: &[crate::model::DriverEvent],
        outputs: &[tool_outputs::ToolOutput],
        apply: impl FnOnce(&mut AgentSession) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let id = state.sessions[index].id;
        debug_assert_eq!(id, change.session_id);
        self.hydrate(&mut state.sessions[index])?;
        let clean = !state.dirty_sessions.contains(&id);
        let persisted = clean
            && self
                .storage
                .lock()
                .as_ref()
                .is_some_and(|s| s.persisted_sessions.contains(&id));
        let previous = if persisted {
            state.sessions[index].list_projection()
        } else {
            state.sessions[index].clone()
        };
        let append = if persisted && !self.desktop_files {
            streaming::TextAppend::capture(&state.sessions[index], change, events)
        } else {
            None
        };
        let result = apply(&mut state.sessions[index]).and_then(|()| {
            state.mark_session_dirty(id);
            self.save_changes(state, None, Some(change), append, outputs)?;
            Ok(())
        });
        if result.is_err() {
            state.sessions[index] = previous;
            if clean {
                state.dirty_sessions.remove(&id);
            }
        }
        result
    }

    /// Apply an already merged patch while holding the caller's catalog lock.
    /// Move replaced transcripts into the undo log instead of cloning them.
    /// Only an explicit deletion creates a tombstone. Blank drafts can be
    /// absent from SQLite without retiring their session identity.
    pub(crate) fn update_sessions(
        &self,
        state: &mut PersistedState,
        projects: Vec<Project>,
        updates: Vec<AgentSession>,
        removed: Option<Uuid>,
    ) -> io::Result<()> {
        self.update_with_change(state, projects, updates, removed, None)
    }

    pub(crate) fn update_with_change(
        &self,
        state: &mut PersistedState,
        projects: Vec<Project>,
        updates: Vec<AgentSession>,
        removed: Option<Uuid>,
        change: Option<&journal::Change>,
    ) -> io::Result<()> {
        let mut ids = HashSet::with_capacity(updates.len());
        for session in &updates {
            if !ids.insert(session.id) || Some(session.id) == removed {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "conflicting task updates",
                ));
            }
        }

        let old_projects = std::mem::replace(&mut state.projects, projects);
        let old_dirty = state.dirty_sessions.clone();
        let old_len = state.sessions.len();
        let mut replaced = Vec::with_capacity(updates.len());
        for session in updates {
            state.mark_session_dirty(session.id);
            if let Some(index) = state.sessions.iter().position(|s| s.id == session.id) {
                replaced.push((
                    index,
                    std::mem::replace(&mut state.sessions[index], session),
                ));
            } else {
                state.sessions.push(session);
            }
        }
        let deleted = removed.and_then(|id| {
            let index = state.sessions.iter().position(|s| s.id == id)?;
            Some((index, state.sessions.remove(index)))
        });
        // A newly registered workspace can still be awaiting its first task
        // on another connection. Only reap the project whose last owner left.
        if let Some((_, session)) = &deleted
            && !state
                .sessions
                .iter()
                .any(|s| s.project_id == session.project_id)
        {
            state
                .projects
                .retain(|p| p.id != session.project_id || !p.is_projectless());
        }

        if let Err(error) = self.save_changes(state, removed, change, None, &[]) {
            if let Some((index, session)) = deleted {
                state.sessions.insert(index, session);
            }
            state.sessions.truncate(old_len);
            for (index, previous) in replaced {
                state.sessions[index] = previous;
            }
            state.projects = old_projects;
            state.dirty_sessions = old_dirty;
            return Err(error);
        }
        Ok(())
    }
}
