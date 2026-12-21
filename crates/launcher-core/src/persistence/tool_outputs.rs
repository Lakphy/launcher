//! Optional, bounded command output. The session JSON contains a readable
//! preview even if the output has expired or an older daemon opens the DB.
//! Normal text commits, history hydration and list reads never open this table.
use super::*;

const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const SESSION_BYTES: usize = 32 * MAX_OUTPUT_BYTES;
const SESSION_ROWS: usize = 512;

// Create the cache only for the first spill. Its lifetime follows the owner
// even when a downgraded writer performs the deletion with foreign_keys off.
const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS launcher_tool_outputs (
        serial INTEGER PRIMARY KEY,
        session_id TEXT NOT NULL,
        output_id TEXT NOT NULL,
        bytes INTEGER NOT NULL,
        body TEXT NOT NULL,
        UNIQUE(session_id, output_id)
    );
    CREATE INDEX IF NOT EXISTS launcher_tool_output_sizes
        ON launcher_tool_outputs(session_id, serial DESC, bytes);
    CREATE TRIGGER IF NOT EXISTS launcher_tool_output_cleanup
        AFTER DELETE ON sessions BEGIN
            DELETE FROM launcher_tool_outputs WHERE session_id = OLD.id;
        END;";

/// A completed command is projected before wire encoding. Keep the original
/// body until the transaction commits so a cache failure can fall back inline.
pub(crate) struct ToolOutput {
    id: Uuid,
    body: String,
    unabridged: Option<String>,
    duplicate_detail: bool,
}

impl ToolOutput {
    pub(crate) fn project(item: &mut crate::model::ActivityItem) -> Option<Self> {
        if item.kind != crate::model::ActivityKind::Command
            || !item.complete
            || item.output_ref.is_some()
            || item.output.as_ref().is_none_or(|s| s.len() <= 4096)
        {
            return None;
        }
        let body = item.output.take()?;
        let id = Uuid::new_v4();
        let duplicate_detail = item.detail.as_ref() == Some(&body);
        if duplicate_detail {
            item.detail = None;
        }
        item.output = Some(format!("{}\n…", &body[..body.floor_char_boundary(256)]));
        item.output_ref = Some(id);
        // Prepare the bounded copy before taking the catalog lock. Retain
        // both the command's opening context and its final diagnostics.
        let (body, unabridged) = if body.len() > MAX_OUTPUT_BYTES {
            const OMITTED: &str = "\n\n… output truncated …\n\n";
            let side = (MAX_OUTPUT_BYTES - OMITTED.len()) / 2;
            let head = body.floor_char_boundary(side);
            let tail = body.ceil_char_boundary(body.len() - side);
            (
                format!("{}{OMITTED}{}", &body[..head], &body[tail..]),
                Some(body),
            )
        } else {
            (body, None)
        };
        Some(Self {
            id,
            body,
            unabridged,
            duplicate_detail,
        })
    }

    pub(crate) fn restore(self, events: &mut [crate::model::DriverEvent]) {
        for event in events {
            if let crate::model::DriverEvent::RichActivity(item) = event
                && item.output_ref == Some(self.id)
            {
                let body = self.unabridged.unwrap_or(self.body);
                if self.duplicate_detail {
                    item.detail = Some(body.clone());
                }
                item.output = Some(body);
                item.output_ref = None;
                return;
            }
        }
    }
}

/// Distinguish a recoverable cache failure from session, journal or fan-out
/// failures. Only this error is safe to retry with the original inline body.
#[derive(Debug)]
struct CacheWriteError(io::Error);
impl std::fmt::Display for CacheWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for CacheWriteError {}

pub(crate) fn failed(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .and_then(io::Error::get_ref)
        .is_some_and(|cause| cause.is::<CacheWriteError>())
}

pub(crate) fn missing_session() -> anyhow::Error {
    io::Error::other(CacheWriteError(io::Error::new(
        io::ErrorKind::NotFound,
        "tool output has no owning session",
    )))
    .into()
}

pub(super) fn write(
    tx: &rusqlite::Transaction<'_>,
    session_id: Uuid,
    outputs: &[ToolOutput],
) -> io::Result<()> {
    write_batch(tx, session_id, outputs).map_err(|error| io::Error::other(CacheWriteError(error)))
}

fn write_batch(
    tx: &rusqlite::Transaction<'_>,
    session_id: Uuid,
    outputs: &[ToolOutput],
) -> io::Result<()> {
    tx.execute_batch(SCHEMA).map_err(to_io_error)?;
    let session = session_id.to_string();
    for output in outputs {
        let text = &output.body;
        if text.len() > MAX_OUTPUT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "tool output exceeds the 1 MiB limit",
            ));
        }
        let inserted = tx
            .execute(
                "INSERT OR REPLACE INTO launcher_tool_outputs(session_id, output_id, bytes, body)
             SELECT ?1, ?2, ?3, ?4 FROM sessions WHERE id = ?1
               AND NOT EXISTS (SELECT 1 FROM session_tombstones WHERE session_id = ?1)",
                params![session, output.id.to_string(), text.len(), text],
            )
            .map_err(to_io_error)?;
        if inserted != 1 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "tool output session not found",
            ));
        }
    }
    // Body, eviction, compact detail, and journal must all commit together.
    tx.execute(
        "DELETE FROM launcher_tool_outputs WHERE serial IN (
            SELECT serial FROM (
                SELECT serial, sum(bytes) OVER (ORDER BY serial DESC) AS total,
                       row_number() OVER (ORDER BY serial DESC) AS position
                FROM launcher_tool_outputs INDEXED BY launcher_tool_output_sizes
                WHERE session_id = ?1
            ) WHERE total > ?2 OR position > ?3
         )",
        params![session, SESSION_BYTES, SESSION_ROWS],
    )
    .map_err(to_io_error)?;
    Ok(())
}

impl StateStore {
    #[cfg(test)]
    pub(crate) fn store_tool_output(
        &self,
        session_id: Uuid,
        output_id: Uuid,
        text: &str,
    ) -> io::Result<()> {
        self.with_db(|db| {
            let tx = db.unchecked_transaction().map_err(to_io_error)?;
            write_batch(
                &tx,
                session_id,
                &[ToolOutput {
                    id: output_id,
                    body: text.to_owned(),
                    unabridged: None,
                    duplicate_detail: false,
                }],
            )?;
            tx.commit().map_err(to_io_error)
        })
    }

    pub(crate) fn read_tool_output(
        &self,
        session_id: Uuid,
        output_id: Uuid,
    ) -> io::Result<Option<String>> {
        self.with_db(|db| {
            let exists: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='launcher_tool_outputs')",
                [], |row| row.get(0),
            ).map_err(to_io_error)?;
            if !exists {
                return Ok(None);
            }
            db.query_row(
                "SELECT body FROM launcher_tool_outputs WHERE session_id=?1 AND output_id=?2
                    AND EXISTS (SELECT 1 FROM sessions WHERE id=?1)
                    AND NOT EXISTS (SELECT 1 FROM session_tombstones WHERE session_id=?1)",
                params![session_id.to_string(), output_id.to_string()],
                |row| row.get(0),
            ).optional().map_err(to_io_error)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture() -> (Scratch, StateStore, PersistedState) {
        let root =
            Scratch(std::env::temp_dir().join(format!("launcher-output-{}", Uuid::new_v4())));
        let store = StateStore::daemon(root.0.join("app.db"));
        let mut state = PersistedState::fresh(root.0.clone());
        let first = &mut state.sessions[0];
        first.begin_turn("first");
        let mut other = AgentSession::new(first.project_id, first.provider);
        other.begin_turn("second");
        state.sessions.push(other);
        store.save(&mut state).unwrap();
        (root, store, state)
    }

    #[test]
    fn oversized_output_keeps_its_final_diagnostic_and_restores_the_original_on_failure() {
        use crate::model::{ActivityItem, ActivityKind, DriverEvent};
        let raw = format!("start{}final error", "🚀".repeat(MAX_OUTPUT_BYTES / 4));
        let mut item = ActivityItem::new(None, ActivityKind::Command, "run", None, true);
        item.output = Some(raw.clone());
        let output = ToolOutput::project(&mut item).unwrap();
        assert!(output.body.len() <= MAX_OUTPUT_BYTES);
        assert!(output.body.starts_with("start"));
        assert!(output.body.contains("output truncated"));
        assert!(output.body.ends_with("final error"));
        let mut events = [DriverEvent::RichActivity(item)];
        output.restore(&mut events);
        assert!(matches!(&events[0], DriverEvent::RichActivity(item)
            if item.output.as_ref() == Some(&raw) && item.output_ref.is_none()));
    }

    #[test]
    fn output_is_scoped_persistent_and_retired_in_the_session_transaction() -> io::Result<()> {
        let (root, store, state) = fixture();
        let first = state.sessions[0].id;
        let second = state.sessions[1].id;
        let output = Uuid::new_v4();
        assert_eq!(store.read_tool_output(first, output)?, None);
        store.store_tool_output(first, output, "one\0🙂")?;
        assert_eq!(store.read_tool_output(second, output)?, None);
        store.store_tool_output(second, output, "two")?;
        drop(store);
        let store = StateStore::daemon(root.0.join("app.db"));
        let mut state = store.load()?;
        assert_eq!(
            store.read_tool_output(first, output)?.as_deref(),
            Some("one\0🙂")
        );
        let projects = state.projects.clone();
        let db = Connection::open(store.path()).map_err(to_io_error)?;
        db.execute_batch("CREATE TRIGGER abort_delete BEFORE INSERT ON session_events WHEN NEW.kind='delete' BEGIN SELECT RAISE(ABORT,'injected'); END;").map_err(to_io_error)?;
        assert!(
            store
                .update_sessions(&mut state, projects.clone(), vec![], Some(first))
                .is_err()
        );
        assert!(store.read_tool_output(first, output)?.is_some());
        db.execute_batch("DROP TRIGGER abort_delete")
            .map_err(to_io_error)?;
        store.update_sessions(&mut state, projects, vec![], Some(first))?;
        assert_eq!(store.read_tool_output(first, output)?, None);
        let remaining: usize = db
            .query_row(
                "SELECT COUNT(*) FROM launcher_tool_outputs WHERE session_id=?1",
                [first.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
        assert_eq!(
            store
                .store_tool_output(first, output, "late")
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            store.read_tool_output(second, output)?.as_deref(),
            Some("two")
        );
        Ok(())
    }

    #[test]
    fn budget_counts_utf8_bytes_refreshes_replacements_and_evicts_oldest_per_session()
    -> io::Result<()> {
        let (_root, store, state) = fixture();
        let first = state.sessions[0].id;
        let second = state.sessions[1].id;
        let stale = Uuid::new_v4();
        let updated = Uuid::new_v4();
        store.store_tool_output(second, stale, "other session")?;
        store.store_tool_output(first, updated, "old")?;
        store.store_tool_output(first, stale, "🙂")?;
        store.store_tool_output(first, updated, "new")?;
        let body = "🙂".repeat(MAX_OUTPUT_BYTES / 4);
        assert_eq!(
            store
                .store_tool_output(first, updated, &format!("{body}x"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        for _ in 0..(SESSION_BYTES / MAX_OUTPUT_BYTES - 1) {
            store.store_tool_output(first, Uuid::new_v4(), &body)?;
        }
        let latest = Uuid::new_v4();
        store.store_tool_output(first, latest, &body[..MAX_OUTPUT_BYTES - 4])?;
        assert_eq!(store.read_tool_output(first, stale)?, None);
        assert_eq!(
            store.read_tool_output(first, updated)?.as_deref(),
            Some("new")
        );
        assert_eq!(
            store.read_tool_output(first, latest)?.unwrap().len(),
            MAX_OUTPUT_BYTES - 4
        );
        assert_eq!(
            store.read_tool_output(second, stale)?.as_deref(),
            Some("other session")
        );
        Ok(())
    }
}
