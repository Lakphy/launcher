use super::*;
use crate::PROGRAMS;
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::path::PathBuf;

struct Fixture {
    root: PathBuf,
    plan: Uuid,
    target: Target,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn install_bytes(root: &Path, build: &str, version: &str) -> Result<Selection> {
    let release = root.join("releases").join(build);
    fs::create_dir_all(&release)?;
    let mut hashes = Vec::new();
    for name in PROGRAMS {
        let file = release.join(name);
        fs::write(&file, format!("{name}:{build}"))?;
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700))?;
        hashes.push(crate::digest(&file)?);
    }
    Ok(Selection {
        schema: 1,
        build_id: build.into(),
        version: version.into(),
        sha256: hashes.try_into().unwrap(),
    })
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

impl Fixture {
    fn publish(&self, target: &Target) -> Result<()> {
        let key = Ed25519KeyPair::from_seed_unchecked(&[73u8; 32]).unwrap();
        let payload = serde_json::to_string(target)?;
        let signature = hex(key.sign(payload.as_bytes()).as_ref());
        replace(
            &self.root.join("stable.json"),
            &json!({"payload":payload,"signature":signature}),
        )
    }
    // Signed metadata for two synthetic releases. No files are executed. These tests
    // exercise the journal independently of the two-build executable smoke test.
    fn new() -> Result<Self> {
        let root = std::env::temp_dir().join(format!("launcher-recovery-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        for dir in ["data", "updates", "staging", "releases"] {
            fs::create_dir(root.join(dir))?;
        }
        let config = Config {
            schema: 1,
            instance_id: Uuid::new_v4(),
            bind: "127.0.0.1:0".parse()?,
            tls_cert: None,
            tls_key: None,
            allowed_origins: vec![],
            background_quota: false,
        };
        replace(&root.join("host.json"), &config)?;
        let from = install_bytes(&root, BUILD, VERSION)?;
        replace(&root.join("current.json"), &from)?;
        let to = install_bytes(&root, "new-build", "9999.0.0")?;
        let db = rusqlite::Connection::open(root.join("data/app.db"))?;
        db.execute_batch(
            "CREATE TABLE migrations(tag TEXT); INSERT INTO migrations VALUES ('baseline');
            CREATE TABLE projects(id); CREATE TABLE sessions(id); CREATE TABLE session_details(id);
            CREATE TABLE messages(id); INSERT INTO messages VALUES ('keep');
            CREATE TABLE session_heads(revision); INSERT INTO session_heads VALUES (41);",
        )?;
        let (platform, suffix) = super::distribution::platform()?;
        let target: Target = serde_json::from_value(json!({
            "schema":1,"channel":"stable","product":"Launcher","platform":platform,
            "packageName":format!("@lakphy/launcher-daemon-{suffix}"),
            "version":to.version,"buildId":to.build_id,"sequence":2,"expiresAt":now()+3600,
            "sourceVersion":VERSION,"sourceBuildId":BUILD,"revoked":false,"bootstrapVersion":1,
            "protocolVersion":launcher_client::PROTOCOL_VERSION,"managementProtocol":1,
            "databaseMigrations":1,"archiveSize":1,"archiveSha256":hex_digest(b"fixture"),
            "binaries":to.sha256.map(|sha|json!({"size":1,"sha256":sha}))
        }))?;
        let key = Ed25519KeyPair::from_seed_unchecked(&[73u8; 32]).unwrap();
        replace(
            &root.join("updates/trust.json"),
            &json!({"schema":1,"source":root,"publicKey":hex(key.public_key().as_ref())}),
        )?;
        let payload = serde_json::to_string(&target)?;
        let sig = key.sign(payload.as_bytes());
        replace(
            &root.join("stable.json"),
            &json!({"payload":payload,"signature":hex(sig.as_ref())}),
        )?;
        let plan = serde_json::from_value(check(&root)?["planId"].clone())?;
        Ok(Self { root, plan, target })
    }

    fn request(&self, request: Uuid, mode: &str, blockers: &[String]) -> Result<Value> {
        apply(
            &self.root,
            request,
            self.plan,
            &self.target.archive_sha256,
            mode,
            blockers,
            &self.target.version,
            BUILD,
            "first-device",
        )
    }

    fn armed(&self) -> Result<Uuid> {
        self.request(Uuid::new_v4(), "now", &[])?;
        let id = stage(&self.root, &[])?.context("expected staged candidate")?;
        assert!(arm(&self.root, id, &[])?);
        assert_eq!(get(&self.root, Some(id), None)?["state"], "switching");
        Ok(id)
    }
}

#[test]
fn backup_includes_committed_wal_frames_and_excludes_uncommitted_edits() -> Result<()> {
    let f = Fixture::new()?;
    let db = rusqlite::Connection::open(f.root.join("data/app.db"))?;
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA wal_autocheckpoint=0;
         INSERT INTO messages VALUES ('committed');
         BEGIN;
         INSERT INTO messages VALUES ('pending');",
    )?;
    let id = Uuid::new_v4();
    recovery::backup(&f.root, id, 1)?;
    db.execute_batch("ROLLBACK")?;

    let snapshot = rusqlite::Connection::open_with_flags(
        f.root.join(format!("updates/{id}.sqlite")),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let messages = snapshot
        .prepare("SELECT id FROM messages ORDER BY rowid")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(messages, ["keep", "committed"]);
    Ok(())
}

#[test]
fn retries_merge_and_cancel_wins_before_switch() -> Result<()> {
    let f = Fixture::new()?;
    let busy = ["pty:1".to_string()];
    assert_eq!(
        f.request(Uuid::new_v4(), "now", &busy)
            .unwrap_err()
            .to_string(),
        "busy"
    );
    let request = Uuid::new_v4();
    let waiting = f.request(request, "whenIdle", &busy)?;
    let id = serde_json::from_value(waiting["operationId"].clone())?;
    assert_eq!(waiting["state"], "waitingForIdle");
    assert_eq!(waiting, f.request(request, "whenIdle", &[])?);
    assert!(f.request(request, "now", &[]).is_err());
    assert!(
        apply(
            &f.root,
            request,
            f.plan,
            &f.target.archive_sha256,
            "whenIdle",
            &[],
            "wrong",
            BUILD,
            "first-device"
        )
        .is_err()
    );
    let second = Uuid::new_v4();
    let mut joined = waiting.clone();
    joined["requestId"] = json!(second);
    assert_eq!(f.request(second, "whenIdle", &[])?, joined);
    assert_eq!(get(&f.root, None, Some(second))?, joined);
    assert_eq!(get(&f.root, Some(id), None)?, waiting);
    assert!(stage(&f.root, &busy)?.is_none());
    assert_eq!(stage(&f.root, &[])?, Some(id));
    assert_eq!(cancel(&f.root, id)?["state"], "cancelled");
    assert!(!arm(&f.root, id, &[])?);
    assert!(!pending(&f.root));
    assert_eq!(get(&f.root, None, Some(second))?["state"], "cancelled");
    Ok(())
}

#[test]
fn merged_or_retried_approval_does_not_replace_the_original_owner() -> Result<()> {
    let f = Fixture::new()?;
    let request = Uuid::new_v4();
    let accepted = f.request(request, "whenIdle", &[])?;
    let id: Uuid = serde_json::from_value(accepted["operationId"].clone())?;
    let owner = f.root.join(format!("updates/{id}.owner"));
    assert_eq!(crate::read_private(&owner)?, b"first-device");
    for retry in [request, Uuid::new_v4()] {
        let mut joined = accepted.clone();
        joined["requestId"] = json!(retry);
        assert_eq!(
            apply(
                &f.root,
                retry,
                f.plan,
                &f.target.archive_sha256,
                "whenIdle",
                &[],
                &f.target.version,
                BUILD,
                "other-device"
            )?,
            joined
        );
        assert_eq!(crate::read_private(&owner)?, b"first-device");
    }
    let cancelled = revoke_reservation(&f.root, id)?;
    assert_eq!(cancelled["state"], "cancelled");
    assert_eq!(cancelled["error"], "credentialRevoked");
    assert_eq!(cancelled, cancel(&f.root, id)?);
    assert!(stage(&f.root, &[])?.is_none());
    Ok(())
}

#[test]
fn lost_poll_marker_or_interrupted_handoff_never_opens_admission() -> Result<()> {
    let f = Fixture::new()?;
    f.armed()?;
    fs::remove_file(f.root.join("updates/pending"))?;
    assert!(verifying(&f.root));
    assert!(health(&f.root, true).is_err());
    bootstrap(&f.root)?;
    fs::remove_file(f.root.join("updates/pending"))?;
    assert!(verifying(&f.root));
    assert!(!health(&f.root, false)?);
    assert!(verifying(&f.root));
    bootstrap(&f.root)?;
    assert!(health(&f.root, true)?);
    assert!(!verifying(&f.root));
    Ok(())
}

#[test]
fn newer_revocation_before_bootstrap_blocks_the_switch() -> Result<()> {
    let f = Fixture::new()?;
    f.armed()?;
    {
        let mut locked = Locked::open(&f.root)?;
        let mut revoked = f.target.clone();
        revoked.sequence += 1;
        revoked.revoked = true;
        locked.journal.advance(&revoked)?;
        locked.save()?;
    }
    bootstrap(&f.root)?;
    assert_eq!(Selection::current(&f.root)?.0.build_id, BUILD);
    assert_eq!(get(&f.root, None, None)?["state"], "failed");
    Ok(())
}

#[test]
fn signed_refresh_keeps_approval_but_replay_or_replacement_never_does() -> Result<()> {
    let f = Fixture::new()?;
    let accepted = f.request(Uuid::new_v4(), "whenIdle", &[])?;
    let mut refresh = f.target.clone();
    refresh.sequence += 1;
    refresh.expires_at += 600;
    f.publish(&refresh)?;
    let id = stage(&f.root, &[])?.context("same artifact should remain eligible")?;
    assert_eq!(accepted["operationId"], json!(id));
    let mut revoked = refresh.clone();
    revoked.revoked = true;
    revoked.sequence += 1;
    f.publish(&revoked)?;
    assert_eq!(check(&f.root).unwrap_err().to_string(), "updateRevoked");
    assert!(!arm(&f.root, id, &[])?);
    assert_eq!(get(&f.root, Some(id), None)?["error"], "updateRevoked");
    f.publish(&refresh)?;
    assert_eq!(check(&f.root).unwrap_err().to_string(), "staleMetadata");
    assert_eq!(Selection::current(&f.root)?.0.build_id, BUILD);
    Ok(())
}

#[test]
fn ambiguous_switch_acknowledgement_never_resumes_old_admission() -> Result<()> {
    let f = Fixture::new()?;
    let op = f.armed()?;
    assert!(reconcile_arm(&f.root, op)?);
    assert!(reconcile_arm(&f.root, Uuid::new_v4()).is_err());
    assert_eq!(get(&f.root, Some(op), None)?["state"], "switching");
    Ok(())
}

#[test]
fn failed_final_probe_cannot_announce_success_or_rollback() -> Result<()> {
    let f = Fixture::new()?;
    let id = f.armed()?;
    bootstrap(&f.root)?;
    {
        let mut locked = Locked::open(&f.root)?;
        locked.journal.active_mut(id)?.transition(Committing);
        locked.save()?;
    }
    assert!(finish_commit(&f.root, false).is_err());
    assert_eq!(get(&f.root, Some(id), None)?["state"], "needsRecovery");
    assert!(bootstrap(&f.root).is_err());
    assert_eq!(Selection::current(&f.root)?.0.build_id, "new-build");
    Ok(())
}

#[test]
fn interrupted_precommit_switch_rolls_back_only_the_programs() -> Result<()> {
    let f = Fixture::new()?;
    let id = f.armed()?;
    assert_eq!(cancel(&f.root, id).unwrap_err().to_string(), "tooLate");
    bootstrap(&f.root)?;
    assert_eq!(Selection::current(&f.root)?.0.build_id, "new-build");
    // Simulate a crash before candidate health confirmation.
    bootstrap(&f.root)?;
    assert_eq!(Selection::current(&f.root)?.0.build_id, BUILD);
    assert!(health(&f.root, true)?);
    assert_eq!(get(&f.root, None, None)?["state"], "rolledBack");
    assert!(f.root.join(format!("updates/{id}.sqlite")).is_file());
    Ok(())
}

#[test]
fn committed_selection_cannot_rollback_after_a_power_loss() -> Result<()> {
    let f = Fixture::new()?;
    let id = f.armed()?;
    bootstrap(&f.root)?;
    {
        let mut lock = Locked::open(&f.root)?;
        lock.journal.active_mut(id)?.transition(Committing);
        lock.save()?;
    }
    let db = rusqlite::Connection::open(f.root.join("data/app.db"))?;
    db.execute("INSERT INTO messages VALUES ('new')", [])?;
    bootstrap(&f.root)?;
    assert_eq!(Selection::current(&f.root)?.0.build_id, "new-build");
    assert!(health(&f.root, false).is_err());
    assert_eq!(get(&f.root, None, None)?["state"], "needsRecovery");
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get::<_, i64>(0))?,
        2
    );
    Ok(())
}

#[test]
fn rejected_signature_or_baseline_never_selects_candidate() -> Result<()> {
    let f = Fixture::new()?;
    let invalid = apply(
        &f.root,
        Uuid::new_v4(),
        f.plan,
        &f.target.archive_sha256,
        "now",
        &[],
        &f.target.version,
        "wrong",
        "first-device",
    );
    assert!(invalid.is_err());
    f.request(Uuid::new_v4(), "now", &[])?;
    replace(
        &f.root.join("stable.json"),
        &json!({"signature":"00".repeat(64),"payload":"{}"}),
    )?;
    assert!(stage(&f.root, &[])?.is_none());
    assert_eq!(get(&f.root, None, None)?["error"], "invalidSignature");
    assert_eq!(Selection::current(&f.root)?.0.build_id, BUILD);
    Ok(())
}

#[test]
fn repair_requires_exclusive_ownership_and_preserves_the_database() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.root.join("data/app.db");
    let before = crate::digest(&path)?;
    let lock = File::create(f.root.join("manager.lock"))?;
    lock.try_lock()?;
    assert!(repair(&f.root).is_err());
    drop(lock);
    let report = repair(&f.root)?;
    assert_eq!(report["bootstrapRepaired"], true);
    assert_eq!(crate::digest(&path)?, before);
    assert_eq!(
        crate::digest(&f.root.join("launcher-bootstrap"))?,
        Selection::current(&f.root)?.0.sha256[0]
    );
    Ok(())
}

#[test]
fn startup_reconciles_only_the_advisory_poll_marker() -> Result<()> {
    let f = Fixture::new()?;
    let reservation = f.request(Uuid::new_v4(), "whenIdle", &[])?;
    fs::remove_file(f.root.join("updates/pending"))?;
    bootstrap(&f.root)?;
    assert!(pending(&f.root));
    cancel(
        &f.root,
        serde_json::from_value(reservation["operationId"].clone())?,
    )?;
    replace(&f.root.join("updates/pending"), &1)?;
    bootstrap(&f.root)?;
    assert!(!pending(&f.root));
    Ok(())
}

#[test]
fn equal_length_edits_and_revision_changes_forbid_rollback_without_touching_live_data() -> Result<()>
{
    for mutation in [
        "UPDATE messages SET id='edit' WHERE id='keep'",
        "UPDATE session_heads SET revision=42 WHERE revision=41",
    ] {
        let f = Fixture::new()?;
        f.armed()?;
        bootstrap(&f.root)?;
        let file = f.root.join("data/app.db");
        let db = rusqlite::Connection::open(&file)?;
        assert_eq!(db.execute(mutation, [])?, 1);
        drop(db);
        let digest = crate::digest(&file)?;
        let error = bootstrap(&f.root).unwrap_err();
        assert_eq!(error.to_string(), "needsRecovery");
        assert_eq!(get(&f.root, None, None)?["state"], "needsRecovery");
        assert_eq!(Selection::current(&f.root)?.0.build_id, "new-build");
        assert_eq!(
            crate::digest(&file)?,
            digest,
            "verification modified live data"
        );
    }
    Ok(())
}

#[test]
fn incompatible_migration_refuses_a_plan_and_invalidates_unaccepted_plans() -> Result<()> {
    let f = Fixture::new()?;
    let db = rusqlite::Connection::open(f.root.join("data/app.db"))?;
    db.execute("INSERT INTO migrations VALUES ('future')", [])?;
    assert_eq!(
        check(&f.root).unwrap_err().to_string(),
        "incompatibleUpdate"
    );
    assert!(f.request(Uuid::new_v4(), "now", &[]).is_err());
    assert!(!pending(&f.root));
    Ok(())
}
