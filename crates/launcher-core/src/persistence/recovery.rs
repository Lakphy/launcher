//! The daemon is the only SQLite writer for a given data directory. Its
//! in-memory catalog must follow exactly the same commit boundary as SQLite.
use super::*;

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

    /// Saving a capture can fail after Git has already published the ref.
    /// Undo just this field, without copying the rest of the transcript.
    pub(crate) fn save_checkpoint(
        &self,
        state: &mut PersistedState,
        session_index: usize,
        turn_index: usize,
        checkpoint: crate::model::Checkpoint,
    ) -> io::Result<()> {
        let session = &mut state.sessions[session_index];
        let id = session.id;
        let previous = session.turns[turn_index].checkpoint.replace(checkpoint);
        let marked = state.dirty_sessions.insert(id);
        if let Err(error) = self.save(state) {
            state.sessions[session_index].turns[turn_index].checkpoint = previous;
            if marked {
                state.dirty_sessions.remove(&id);
            }
            return Err(error);
        }
        Ok(())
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
        let result = apply(&mut state.sessions[index]).and_then(|()| {
            state.mark_session_dirty(id);
            self.save_changes(state, None, Some(change))?;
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
        let projects_in_use: HashSet<_> = state.sessions.iter().map(|s| s.project_id).collect();
        state
            .projects
            .retain(|p| !p.is_projectless() || projects_in_use.contains(&p.id));

        if let Err(error) = self.save_changes(state, removed, change) {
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
