//! Bounded observations kept beside the daemon's database so remote clients see
//! the history of the machine that actually owns the provider credentials.
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use launcher_protocol::{
    model::ProviderKind,
    usage::{PlanUsage, QuotaSample},
};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension as _, params};

const WEEK: i64 = 7 * 86400;
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Long-lived SQLite store owned by `LauncherBackend` so concurrent quota
/// probes and history reads share one WAL-configured connection without
/// racing on schema initialization or failing with `SQLITE_BUSY`.
pub struct QuotaHistoryStore {
    db_path: PathBuf,
    connection: Mutex<Option<Connection>>,
}

impl QuotaHistoryStore {
    pub fn for_state_path(state_path: &Path) -> Self {
        Self {
            db_path: state_path.with_file_name("quota-history.db"),
            connection: Mutex::new(None),
        }
    }

    fn with_connection<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let mut guard = self.connection.lock();
        if guard.is_none() {
            *guard = Some(open_connection(&self.db_path)?);
        }
        let db = guard.as_mut().expect("connection initialized");
        f(db)
    }

    pub fn record(&self, key: &str, usage: Option<&PlanUsage>) -> anyhow::Result<()> {
        let at = chrono::Utc::now().timestamp();
        let has_quota = i64::from(usage.is_some_and(PlanUsage::has_quota));
        let serialized = usage.map(serde_json::to_string).transpose()?;
        self.with_connection(|db| {
            let tx = db.transaction()?;
            // Keep the last real reading before the visible window, even across a
            // multi-week shutdown. An unsuccessful check cannot become that anchor.
            tx.execute(
                "DELETE FROM samples WHERE provider = ?1 AND at < ?2 AND minute !=
                COALESCE((SELECT MAX(minute) FROM samples WHERE provider = ?1 AND at < ?2
                    AND usage IS NOT NULL), -1)",
                params![key, at - WEEK],
            )?;
            tx.execute(
                "INSERT INTO samples (provider, minute, at, usage, has_quota)
                VALUES (?1, ?2, ?3, ?4, ?5)
                ON CONFLICT(provider, minute) DO UPDATE SET
                    at = excluded.at,
                    usage = excluded.usage,
                    has_quota = excluded.has_quota
                WHERE excluded.at >= samples.at
                    AND (excluded.usage IS NOT NULL OR samples.usage IS NULL)",
                params![key, at / 60, at, serialized, has_quota],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn load(
        &self,
        provider: ProviderKind,
        disabled: &[ProviderKind],
        key: impl Fn(ProviderKind) -> String,
    ) -> anyhow::Result<(Vec<QuotaSample>, Vec<ProviderKind>)> {
        if !self.db_path.exists() && self.connection.lock().is_none() {
            return Ok((Vec::new(), Vec::new()));
        }
        // Resolve identities before taking the database lock.
        let keys = ProviderKind::ALL
            .into_iter()
            .filter(|kind| !disabled.contains(kind))
            .map(|kind| (kind, key(kind)))
            .collect::<Vec<_>>();
        let cutoff = chrono::Utc::now().timestamp() - WEEK;
        self.with_connection(|db| {
            let tx = db.transaction()?;
            // Use the indexed `has_quota` column instead of reparsing JSON across
            // every provider's full 7-day window.
            let mut has_data = tx.prepare(&format!(
                "SELECT EXISTS(SELECT 1 FROM samples WHERE {VISIBLE_SAMPLES} AND has_quota = 1)"
            ))?;
            let mut providers = Vec::new();
            for (kind, key) in &keys {
                if has_data.query_row(params![key, cutoff], |row| row.get::<_, bool>(0))? {
                    providers.push(*kind);
                }
            }
            let Some((_, key)) = keys.iter().find(|(kind, _)| *kind == provider) else {
                return Ok((Vec::new(), providers));
            };
            let mut stmt = tx.prepare(&format!(
                "SELECT at, usage FROM samples WHERE {VISIBLE_SAMPLES} ORDER BY minute"
            ))?;
            let mut rows = stmt.query(params![key, cutoff])?;
            let mut samples = Vec::new();
            while let Some(row) = rows.next()? {
                samples.push(QuotaSample {
                    at: row.get(0)?,
                    usage: row
                        .get::<_, Option<String>>(1)?
                        .map(|json| serde_json::from_str(&json))
                        .transpose()?,
                });
            }
            Ok((samples, providers))
        })
    }

    /// Return the most recent non-empty quota snapshot recorded for `provider`,
    /// used to preserve fields (like banked resets) when a partial live stream
    /// update arrives.
    pub fn latest_usage(&self, key: &str) -> anyhow::Result<Option<PlanUsage>> {
        if !self.db_path.exists() && self.connection.lock().is_none() {
            return Ok(None);
        }
        self.with_connection(|db| {
            let json = db
                .query_row(
                    "SELECT usage FROM samples WHERE provider = ?1 AND usage IS NOT NULL
                    ORDER BY minute DESC LIMIT 1",
                    params![key],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            json.map(|text| serde_json::from_str(&text))
                .transpose()
                .map_err(Into::into)
        })
    }
}

fn open_connection(db_path: &Path) -> anyhow::Result<Connection> {
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let db = Connection::open(db_path)?;
    db.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    db.execute_batch(
        "PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        CREATE TABLE IF NOT EXISTS samples (
            provider TEXT NOT NULL,
            minute INTEGER NOT NULL,
            at INTEGER NOT NULL,
            usage TEXT,
            has_quota INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY(provider, minute)
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS samples_at ON samples(at);",
    )?;
    ensure_has_quota_column(&db)?;
    db.execute_batch(
        "CREATE INDEX IF NOT EXISTS samples_provider_quota ON samples(provider, has_quota, at);",
    )?;
    Ok(db)
}

/// Migrate databases created before `has_quota` existed and backfill their rows
/// in one transaction.
fn ensure_has_quota_column(db: &Connection) -> anyhow::Result<()> {
    let mut stmt = db.prepare("PRAGMA table_info(samples)")?;
    let mut has_column = false;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)?.eq_ignore_ascii_case("has_quota") {
            has_column = true;
            break;
        }
    }
    drop(rows);
    drop(stmt);
    if !has_column {
        db.execute_batch(
            "ALTER TABLE samples ADD COLUMN has_quota INTEGER NOT NULL DEFAULT 0;
            UPDATE samples SET has_quota = 1
            WHERE usage IS NOT NULL AND (
                json_array_length(usage, '$.windows') > 0
                OR json_array_length(usage, '$.balances') > 0
                OR json_array_length(usage, '$.bankedResets') > 0
            );",
        )?;
    }
    Ok(())
}

// The chart and the tab order must include exactly the same retained anchor.
const VISIBLE_SAMPLES: &str = "provider = ?1 AND (at >= ?2 OR minute = (
    SELECT MAX(minute) FROM samples WHERE provider = ?1 AND at < ?2 AND usage IS NOT NULL))";

#[cfg(test)]
pub fn record(
    state: &Path,
    provider: ProviderKind,
    usage: Option<&PlanUsage>,
) -> anyhow::Result<()> {
    QuotaHistoryStore::for_state_path(state).record(provider.id(), usage)
}

#[cfg(test)]
pub fn load(
    state: &Path,
    provider: ProviderKind,
    disabled: &[ProviderKind],
) -> anyhow::Result<(Vec<QuotaSample>, Vec<ProviderKind>)> {
    QuotaHistoryStore::for_state_path(state).load(provider, disabled, |p| p.id().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_summary_uses_visible_numeric_history_including_zero() {
        use ProviderKind::{Amp, Claude, Codex, Cursor, Grok, Pi};
        let dir = std::env::temp_dir().join(format!("launcher-tabs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let state = dir.join("app.db");
        let db = open_connection(&state.with_file_name("quota-history.db")).unwrap();
        let now = chrono::Utc::now().timestamp();
        let empty = r#"{"planLabel":"Pro","windows":[]}"#;
        let window = r#"{"windows":[{"label":"Daily","percent":100.0}]}"#;
        let balance =
            r#"{"windows":[],"balances":[{"label":"Balance","currency":"USD","remaining":0.0}]}"#;
        for (kind, at, usage, has_quota) in [
            (Amp, now, Some(empty), 0),
            (Claude, now, None, 0),
            (Codex, now - 500, Some(window), 1),
            (Codex, now, None, 0),
            (Cursor, now - 2 * WEEK, Some(balance), 1),
            (Grok, now, Some(balance), 1),
            (Pi, now - 3 * WEEK, Some(window), 1),
            (Pi, now - 2 * WEEK, Some(empty), 0),
        ] {
            db.execute(
                "INSERT INTO samples (provider, minute, at, usage, has_quota) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![kind.id(), at / 60, at, usage, has_quota],
            )
            .unwrap();
        }
        drop(db);
        let (_, providers) = load(&state, Amp, &[Grok]).unwrap();
        assert_eq!(providers, [Codex, Cursor]);
        assert_eq!(load(&state, Amp, &[]).unwrap().1, [Codex, Cursor, Grok]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migrates_legacy_samples_table_without_has_quota_column() {
        let dir = std::env::temp_dir().join(format!("launcher-migrate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let state = dir.join("app.db");
        let db_path = state.with_file_name("quota-history.db");
        let now = chrono::Utc::now().timestamp();
        let legacy = Connection::open(&db_path).unwrap();
        legacy
            .execute_batch(
                "CREATE TABLE samples (
                    provider TEXT NOT NULL, minute INTEGER NOT NULL, at INTEGER NOT NULL, usage TEXT,
                    PRIMARY KEY(provider, minute)) WITHOUT ROWID;",
            )
            .unwrap();
        legacy
            .execute(
                "INSERT INTO samples VALUES (?1, ?2, ?3, ?4)",
                params![
                    ProviderKind::Codex.id(),
                    now / 60,
                    now,
                    r#"{"windows":[{"label":"Weekly","percent":25.0}]}"#
                ],
            )
            .unwrap();
        drop(legacy);

        let store = QuotaHistoryStore::for_state_path(&state);
        let (samples, providers) = store
            .load(ProviderKind::Codex, &[], |p| p.id().to_owned())
            .unwrap();
        assert_eq!(samples.len(), 1);
        assert_eq!(providers, [ProviderKind::Codex]);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn quota_history_round_trips_and_keeps_providers_separate() {
        let dir = std::env::temp_dir().join(format!("launcher-quota-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let db = dir.join("app.db");
        let reading = PlanUsage {
            banked_resets: Vec::new(),
            plan_label: Some("Go".into()),
            windows: vec![],
            balances: vec![],
        };
        let old = chrono::Utc::now().timestamp() - 3 * WEEK;
        let conn = open_connection(&db.with_file_name("quota-history.db")).unwrap();
        for at in [old - 600, old] {
            conn.execute(
                "INSERT INTO samples (provider, minute, at, usage, has_quota) VALUES (?1,?2,?3,?4,0)",
                params![
                    ProviderKind::OpenCode.id(),
                    at / 60,
                    at,
                    serde_json::to_string(&reading).unwrap()
                ],
            )
            .unwrap();
        }
        drop(conn);
        record(&db, ProviderKind::OpenCode, Some(&reading)).unwrap();
        record(&db, ProviderKind::Grok, None).unwrap();
        let history = load(&db, ProviderKind::OpenCode, &[]).unwrap().0;
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].at, old);
        assert_eq!(
            load(&db, ProviderKind::OpenCode, &[]).unwrap().0[0]
                .usage
                .as_ref(),
            Some(&reading)
        );
        assert!(
            load(&db, ProviderKind::Grok, &[]).unwrap().0[0]
                .usage
                .is_none()
        );
        assert!(load(&db, ProviderKind::Pi, &[]).unwrap().0.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_records_succeed_under_wal_and_shared_store() {
        use std::sync::Arc;
        let dir =
            std::env::temp_dir().join(format!("launcher-quota-conc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let store = Arc::new(QuotaHistoryStore::for_state_path(&dir.join("app.db")));
        let handles: Vec<_> = ProviderKind::ALL
            .into_iter()
            .map(|provider| {
                let store = Arc::clone(&store);
                std::thread::spawn(move || {
                    let reading = PlanUsage {
                        plan_label: Some("Pro".into()),
                        windows: vec![launcher_protocol::usage::PlanWindow::with_label_kind(
                            "weekly",
                            launcher_protocol::usage::PlanWindowLabel::Period {
                                period: launcher_protocol::usage::PlanWindowPeriod::Weekly,
                                scope: None,
                                prefix: None,
                            },
                            42.0,
                            None,
                        )],
                        balances: Vec::new(),
                        banked_resets: Vec::new(),
                    };
                    store.record(provider.id(), Some(&reading)).unwrap();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let (_, providers) = store
            .load(ProviderKind::Codex, &[], |p| p.id().to_owned())
            .unwrap();
        assert_eq!(providers.len(), ProviderKind::ALL.len());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
