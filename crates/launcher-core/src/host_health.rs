//! Local, read-only diagnostics. A stopped service and a missing, newer or
//! damaged database must all be diagnosable without starting a second writer.
use crate::persistence::{MIGRATIONS, check_migration_history};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::path::Path;

pub fn database_health(data: &Path) -> Result<Value> {
    ensure!(data.symlink_metadata()?.is_dir(), "invalid data directory");
    let db = data.canonicalize()?.join("app.db");
    ensure!(db.symlink_metadata()?.is_file(), "invalid database");
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; BEGIN")?;
    let count = check_migration_history(&conn)?;
    ensure!(count > 0, "empty migration history");
    let check: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    ensure!(check == "ok", "invalid database");
    let mut report = json!({
        "state":if count == MIGRATIONS.len() { "ok" } else { "migrationRequired" },
        "schemaVersion":count, "expectedSchemaVersion":MIGRATIONS.len()
    });
    if count == MIGRATIONS.len() {
        let (sessions, conflicts, review): (i64, i64, i64) = conn.query_row(
            "SELECT (SELECT count(*) FROM sessions), (SELECT count(*) FROM session_conflicts),
             (SELECT count(*) FROM operations WHERE phase='needsReview')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        report["sessions"] = json!(sessions);
        report["archivedConflicts"] = json!(conflicts);
        report["needsReview"] = json!(review);
    }
    Ok(report)
}
