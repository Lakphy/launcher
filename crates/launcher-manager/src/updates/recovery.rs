//! Only the fixed bootstrap changes current.json, after the manager and
//! database writer have relinquished ownership. No live database is replaced.
use super::*;
use ring::digest::{Context as Hash, Digest};
use rusqlite::{
    Connection, OpenFlags,
    backup::{Backup, StepResult},
    types::ValueRef,
};
use std::time::{Duration, Instant};

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Snapshot {
    digest: String,
    migrations: u32,
    rows: [u64; 4],
}

fn db(root: &Path) -> Result<Connection> {
    let data = root.join("data");
    ensure!(data.symlink_metadata()?.is_dir(), "invalidDatabase");
    let database = data.canonicalize()?.join("app.db");
    readonly(&database)
}

fn readonly(database: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // Connection-local options only. Never attach external databases, invoke
    // migration code, checkpoint a live WAL or create a missing database.
    connection.execute_batch(
        "PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;",
    )?;
    Ok(connection)
}

// Hash the logical snapshot, not SQLite page placement, WAL or journal-mode
// headers. Values use explicit type tags, lengths and exact numeric bits.
// Row references are borrowed directly from SQLite to avoid copying large
// transcripts or retaining them outside the current row.
fn hash_rows(db: &Connection, sql: &str, hash: &mut Hash) -> Result<()> {
    let mut statement = db.prepare(sql)?;
    let columns = statement.column_count();
    hash.update(&(columns as u64).to_be_bytes());
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        hash.update(b"R");
        for i in 0..columns {
            match row.get_ref(i)? {
                ValueRef::Null => hash.update(b"N"),
                ValueRef::Integer(value) => {
                    hash.update(b"I");
                    hash.update(&value.to_be_bytes());
                }
                ValueRef::Real(value) => {
                    hash.update(b"F");
                    hash.update(&value.to_bits().to_be_bytes());
                }
                value @ (ValueRef::Text(bytes) | ValueRef::Blob(bytes)) => {
                    hash.update(if matches!(value, ValueRef::Text(_)) {
                        b"T"
                    } else {
                        b"B"
                    });
                    hash.update(&(bytes.len() as u64).to_be_bytes());
                    hash.update(bytes);
                }
            }
        }
    }
    hash.update(b"E");
    Ok(())
}

fn logical_digest(db: &Connection) -> Result<Digest> {
    let mut hash = Hash::new(&SHA256);
    hash_rows(
        db,
        "SELECT type,name,tbl_name,sql FROM main.sqlite_schema ORDER BY type,name",
        &mut hash,
    )?;
    hash_rows(db, "PRAGMA main.user_version", &mut hash)?;
    hash_rows(db, "PRAGMA main.application_id", &mut hash)?;
    let mut tables =
        db.prepare("SELECT name,sql FROM main.sqlite_schema WHERE type='table' ORDER BY name")?;
    let mut rows = tables.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        let definition: String = row.get(1)?;
        // Launcher's schema contains only ordinary rowid tables. Refuse to
        // open virtual tables or guess an order for unrecognized storage.
        ensure!(
            crate::valid_id(&name) && definition.starts_with("CREATE TABLE "),
            "unsupportedDatabase"
        );
        hash_rows(
            db,
            &format!("SELECT rowid,* FROM main.\"{name}\" NOT INDEXED ORDER BY rowid"),
            &mut hash,
        )?;
    }
    Ok(hash.finish())
}

pub(super) fn migration_count(root: &Path) -> Result<u32> {
    Ok(db(root)?.query_row("SELECT COUNT(*) FROM migrations", [], |r| r.get(0))?)
}

fn inspect(db: &Connection, migrations: u32) -> Result<[u64; 4]> {
    let count: u32 = db.query_row("SELECT COUNT(*) FROM migrations", [], |r| r.get(0))?;
    ensure!(count == migrations, "incompatibleDatabase");
    let mut rows = [0; 4];
    for (index, table) in ["projects", "sessions", "session_details", "messages"]
        .iter()
        .enumerate()
    {
        rows[index] = db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?;
    }
    Ok(rows)
}

pub(super) fn backup(root: &Path, id: Uuid, migrations: u32) -> Result<Snapshot> {
    let source = db(root)?;
    let dir = root.join("updates");
    // Logical pages include transactions committed to the WAL which may not
    // yet be reflected in the on-disk length of the main file.
    let pages: u64 = source.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    let page_size: u64 = source.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    crate::storage::require_space(
        &dir,
        pages.checked_mul(page_size).context("invalidDatabase")?,
    )?;
    let path = dir.join(format!("{id}.sqlite"));
    let tmp = dir.join(format!(".{}.sqlite", Uuid::new_v4()));
    new_private(&tmp)?;
    let result = (|| {
        let mut dest = Connection::open(&tmp)?;
        let deadline = Instant::now() + Duration::from_secs(60);
        {
            let backup = Backup::new(&source, &mut dest)?;
            loop {
                ensure!(Instant::now() < deadline, "backupTimeout");
                match backup.step(256)? {
                    StepResult::Done => break,
                    StepResult::More => continue,
                    _ => std::thread::sleep(Duration::from_millis(25)),
                }
            }
        }
        // Produce a single self-contained snapshot even from a WAL database.
        dest.execute_batch("PRAGMA journal_mode=DELETE;")?;
        let check: String = dest.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        ensure!(check == "ok", "invalidBackup");
        let rows = inspect(&dest, migrations)?;
        drop(dest);
        File::open(&tmp)?.sync_all()?;
        let digest = crate::digest(&tmp)?;
        fs::rename(&tmp, &path)?;
        sync_dir(&dir)?;
        Ok(Snapshot {
            digest,
            migrations,
            rows,
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn unchanged(root: &Path, op: &Operation) -> Result<()> {
    let snapshot = op.backup.as_ref().context("missingBackup")?;
    let file = root
        .join("updates")
        .canonicalize()?
        .join(format!("{}.sqlite", op.id));
    ensure!(
        file.symlink_metadata()?.is_file() && crate::digest(&file)? == snapshot.digest,
        "invalidBackup"
    );
    let live = db(root)?;
    let saved = readonly(&file)?;
    // Both comparisons use the same read transaction, including metadata
    // (revisions, event watermarks and operation records can change in place).
    live.execute_batch("BEGIN")?;
    saved.execute_batch("BEGIN")?;
    ensure!(
        inspect(&live, snapshot.migrations)? == snapshot.rows
            && logical_digest(&live)?.as_ref() == logical_digest(&saved)?.as_ref(),
        "databaseChanged"
    );
    Ok(())
}

fn exclusive(path: &Path) -> Result<File> {
    let mut options = File::options();
    options.write(true).truncate(false).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW).mode(0o600);
    }
    let lock = options.open(path)?;
    lock.try_lock().context("instanceBusy")?;
    Ok(lock)
}

fn rollback(root: &Path, op: &mut Operation) -> Result<()> {
    // First-release compatibility policy: the signed target must preserve the
    // schema. Never restore a backup over live writes or an unknown schema.
    op.plan.from.verify(root)?;
    unchanged(root, op)?;
    replace(&root.join("current.json"), &op.plan.from)?;
    op.transition(RollingBack);
    Ok(())
}

pub fn bootstrap(root: &Path) -> Result<()> {
    if !root.join("updates/journal.json").try_exists()? {
        ensure!(!pending(root), "missingUpdateJournal");
        return Ok(());
    }
    let _owner = exclusive(&root.join("manager.lock"))?;
    let mut lock = Locked::open(root)?;
    let Some(op) = lock.journal.operations.last_mut() else {
        if pending(root) {
            lock.save()?;
        }
        return Ok(());
    };
    if op.state.terminal() || op.state.cancellable() {
        if pending(root) == op.state.terminal() {
            lock.save()?;
        }
        return Ok(());
    }
    if op.state == NeedsRecovery {
        bail!("needsRecovery");
    }
    let _writer = exclusive(&root.join("data/app.db.writer.lock"))?;
    let current: Selection =
        serde_json::from_slice(&crate::read_private(&root.join("current.json"))?)?;
    let target = op.plan.target.selection();
    ensure!(
        current == target || current == op.plan.from,
        "inconsistentSelection"
    );
    match op.state {
        Switching if current == op.plan.from => {
            // Persist all recovery information before changing the pointer.
            // A power cut between the pointer and state writes is resolved by
            // comparing current.json with both choices on the next boot.
            let valid = lock.journal.head.as_ref() == Some(&op.plan.target)
                && !op.plan.target.revoked
                && op.plan.target.expires_at > now()
                && target.verify(root).is_ok()
                && unchanged(root, op).is_ok();
            if valid {
                op.plan.from.verify(root)?;
                replace(&root.join("previous.json"), &op.plan.from)?;
                replace(&root.join("current.json"), &target)?;
                op.transition(Verifying);
            } else {
                op.fail("candidateInvalid");
            }
        }
        Switching | Verifying | RollbackPending => {
            op.error = Some("candidateFailed".into());
            if rollback(root, op).is_err() {
                op.transition(NeedsRecovery);
            }
        }
        RollingBack => {
            if current != op.plan.from || op.plan.from.verify(root).is_err() {
                op.transition(NeedsRecovery);
            }
        }
        Committing => {
            // New writes might already exist. Re-check only the selected
            // release, never restore the old database or executable here.
            if current != target || target.verify(root).is_err() {
                op.transition(NeedsRecovery);
            }
        }
        _ => bail!("invalidUpdateJournal"),
    }
    let halted = op.state == NeedsRecovery;
    lock.save()?;
    ensure!(!halted, "needsRecovery");
    Ok(())
}

pub fn health(root: &Path, ready: bool) -> Result<bool> {
    let mut lock = Locked::open(root)?;
    let Some(op) = lock.journal.operations.last_mut() else {
        ensure!(!pending(root), "missingUpdateJournal");
        return Ok(true);
    };
    if op.state == NeedsRecovery {
        bail!("needsRecovery");
    }
    if !op.state.verifying() {
        ensure!(
            op.state.cancellable() || op.state.terminal(),
            "needsRecovery"
        );
        return Ok(true);
    }
    let expected = if op.state == RollingBack {
        op.plan.from.clone()
    } else {
        op.plan.target.selection()
    };
    let verified = ready
        && baseline(root).is_ok_and(|running| running == expected)
        && (op.state != Verifying
            || (lock.journal.head.as_ref() == Some(&op.plan.target)
                && !op.plan.target.revoked
                && op.plan.target.expires_at > now()))
        && (op.state == Committing || unchanged(root, op).is_ok());
    if !verified {
        op.error = Some("healthCheckFailed".into());
        let retry = op.state == Verifying;
        op.transition(if retry {
            RollbackPending
        } else {
            NeedsRecovery
        });
        lock.save()?;
        ensure!(retry, "needsRecovery");
        return Ok(false);
    }
    if op.state == RollingBack {
        op.transition(RolledBack);
    } else {
        // Sync a no-return record before the manager may admit new writes.
        op.transition(Committing);
    }
    lock.save()?;
    Ok(true)
}

/// A lost acknowledgement after the no-return marker is never grounds to
/// roll back. Only a fresh authenticated status probe can confirm success.
pub fn finish_commit(root: &Path, healthy: bool) -> Result<()> {
    let mut lock = Locked::open(root)?;
    let op = lock
        .journal
        .operations
        .last_mut()
        .context("missingUpdateJournal")?;
    ensure!(op.state == Committing, "invalidUpdateJournal");
    let complete = healthy && baseline(root).is_ok_and(|s| s == op.plan.target.selection());
    if complete {
        op.transition(Succeeded);
        op.error = None;
    } else {
        op.transition(NeedsRecovery);
        op.error = Some("postCommitCheckFailed".into());
    }
    lock.save()?;
    ensure!(complete, "needsRecovery");
    Ok(())
}

pub fn handoff(root: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let name = root.file_name().context("invalidInstance")?;
        let program = root.join("launcher-bootstrap");
        ensure!(program.symlink_metadata()?.is_file(), "missingBootstrap");
        let mut cmd = std::process::Command::new(program);
        cmd.args(["service", "run", "--instance"]).arg(name);
        cmd.env_remove(launcher_client::DAEMON_TOKEN_ENV);
        Err(cmd.exec()).context("could not re-enter recovery bootstrap")
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        bail!("unsupportedPlatform")
    }
}

fn restore_program(source: &Path, destination: &Path, expected: &str) -> Result<()> {
    ensure!(source.symlink_metadata()?.is_file(), "missingRepairSource");
    let parent = destination.parent().context("invalidRepairPath")?;
    let tmp = parent.join(format!(".repair-{}", Uuid::new_v4()));
    let result = (|| {
        let mut out = new_private(&tmp)?;
        std::io::copy(&mut File::open(source)?, &mut out)?;
        ensure!(crate::digest(&tmp)? == expected, "repairBuildMismatch");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            out.set_permissions(fs::Permissions::from_mode(0o700))?;
        }
        out.sync_all()?;
        fs::rename(&tmp, destination)?;
        sync_dir(parent)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// Local, stopped-host repair only. Never accept an executable path or a
/// version supplied in a management request, or guess which database to use.
pub fn repair(root: &Path) -> Result<Value> {
    let _owner = exclusive(&root.join("manager.lock"))?;
    ensure!(
        root.join("data").symlink_metadata()?.is_dir(),
        "invalidDatabase"
    );
    let _writer = exclusive(&root.join("data/app.db.writer.lock"))?;
    let mut lock = Locked::open(root)?;
    let current: Selection =
        serde_json::from_slice(&crate::read_private(&root.join("current.json"))?)?;
    ensure!(
        current.schema == 1 && crate::valid_id(&current.build_id),
        "invalidReleaseSelection"
    );
    let releases = root.join("releases");
    ensure!(releases.symlink_metadata()?.is_dir(), "invalidInstallation");
    let release = releases.join(&current.build_id);
    if current.verify(root).is_err() {
        // Repairing an incomplete installation requires the identical offline
        // package, including its original per-program digests.
        ensure!(
            current.version == VERSION && current.build_id == BUILD,
            "matchingReleaseRequired"
        );
        let cli = std::env::current_exe()?;
        let worker = if cli.file_stem().is_some_and(|n| n == "launcher-daemon-cli") {
            "launcher-daemon"
        } else {
            "launcher-worker"
        };
        let sources = [
            cli.clone(),
            cli.with_file_name(worker),
            cli.with_file_name("launcher-manager"),
        ];
        for (source, hash) in sources.iter().zip(&current.sha256) {
            ensure!(
                source.symlink_metadata()?.is_file() && crate::digest(source)? == *hash,
                "repairBuildMismatch"
            );
        }
        if !release.try_exists()? {
            fs::create_dir(&release)?;
        }
        ensure!(release.symlink_metadata()?.is_dir(), "invalidInstallation");
        for (i, program) in crate::PROGRAMS.iter().enumerate() {
            restore_program(&sources[i], &release.join(program), &current.sha256[i])?;
        }
        current.verify(root)?;
    }
    let bootstrap = root.join("launcher-bootstrap");
    if bootstrap.try_exists()? {
        ensure!(bootstrap.symlink_metadata()?.is_file(), "invalidBootstrap");
        let backup = root
            .join("updates")
            .join(format!("bootstrap-{}", Uuid::new_v4()));
        fs::copy(&bootstrap, &backup)?;
        File::open(&backup)?.sync_all()?;
        sync_dir(&root.join("updates"))?;
    }
    restore_program(
        &release.join("launcher-daemon"),
        &bootstrap,
        &current.sha256[0],
    )?;
    if let Some(op) = lock
        .journal
        .operations
        .last_mut()
        .filter(|o| o.state == NeedsRecovery)
    {
        if current == op.plan.target.selection() {
            // Treat ambiguous failure as already committed. Require another
            // full health check and never silently select the older version.
            op.transition(Committing);
        } else {
            ensure!(current == op.plan.from, "inconsistentSelection");
            unchanged(root, op)?;
            op.transition(RollingBack);
        }
        lock.save()?;
    }
    Ok(json!({"schema":1,"instanceId":lock.journal.instance_id,
        "selectedVersion":current.version,"selectedBuildId":current.build_id,
        "bootstrapRepaired":true,"componentsVerified":true,"dataPreserved":true}))
}
