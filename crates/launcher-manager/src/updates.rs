//! Durable, instance-local update state. All paths and executable names are
//! derived on the host. A request only selects a previously checked plan.
//! The manager serializes writes with the same lock used by its bootstrap.
//! Downloads and SQLite copies happen outside this lock so cancel can win.
mod distribution;
mod recovery;

use crate::{BUILD, Config, Selection, VERSION};
use anyhow::{Context, Result, bail, ensure};
use distribution::Target;
pub use recovery::{bootstrap, finish_commit, handoff, health, repair};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn hex_digest(bytes: &[u8]) -> String {
    digest(&SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn new_private(path: &Path) -> Result<File> {
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn replace(file: &Path, data: &impl Serialize) -> Result<()> {
    let dir = file.parent().context("invalidUpdatePath")?;
    let tmp = dir.join(format!(".{}.tmp", Uuid::new_v4()));
    let result = (|| {
        let mut output = new_private(&tmp)?;
        output.write_all(&serde_json::to_vec(data)?)?;
        output.sync_all()?;
        fs::rename(&tmp, file)?;
        sync_dir(dir)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Plan {
    id: Uuid,
    expires_at: u64,
    target: Target,
    from: Selection,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
enum Phase {
    WaitingForIdle,
    Staging,
    Draining,
    BackingUp,
    Switching,
    Verifying,
    RollbackPending,
    RollingBack,
    Committing,
    Succeeded,
    RolledBack,
    NeedsRecovery,
    Failed,
    Cancelled,
}
use Phase::*;

impl Phase {
    fn cancellable(self) -> bool {
        matches!(self, WaitingForIdle | Staging | Draining | BackingUp)
    }
    fn terminal(self) -> bool {
        matches!(self, Succeeded | RolledBack | Failed | Cancelled)
    }
    fn verifying(self) -> bool {
        matches!(self, Verifying | RollingBack | Committing | NeedsRecovery)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Operation {
    id: Uuid,
    request_id: Uuid,
    requests: BTreeMap<Uuid, Uuid>,
    plan: Plan,
    mode: String,
    state: Phase,
    created_at: u64,
    updated_at: u64,
    retry_at: u64,
    blockers: Vec<String>,
    error: Option<String>,
    backup: Option<recovery::Snapshot>,
}

impl Operation {
    fn log_phase(&self) {
        let mut event = launcher_diagnostics::Event::new("manager.update_phase");
        event.request = Some(self.request_id);
        event.operation = Some(match self.state {
            WaitingForIdle => "waitingForIdle",
            Staging => "staging",
            Draining => "draining",
            BackingUp => "backingUp",
            Switching => "switching",
            Verifying => "verifying",
            RollbackPending => "rollbackPending",
            RollingBack => "rollingBack",
            Committing => "committing",
            Succeeded => "succeeded",
            RolledBack => "rolledBack",
            NeedsRecovery => "needsRecovery",
            Failed => "failed",
            Cancelled => "cancelled",
        });
        event.count = Some(self.blockers.len());
        event.cause = self.error.as_deref().map(|code| match code {
            "busy" => "busy",
            "candidateFailed" => "candidateFailed",
            "candidateInvalid" => "candidateInvalid",
            "credentialRevoked" => "credentialRevoked",
            "updateRevoked" => "updateRevoked",
            "healthCheckFailed" => "healthCheckFailed",
            "postCommitCheckFailed" => "postCommitCheckFailed",
            other => staging_error(other),
        });
        match self.state {
            Failed | NeedsRecovery => event.error(),
            RollbackPending | RollingBack | RolledBack => event.warn(),
            _ => event.emit(),
        }
    }

    fn transition(&mut self, state: Phase) {
        self.state = state;
        self.updated_at = now();
        self.retry_at = 0;
        self.blockers.clear();
    }
    fn fail(&mut self, code: &str) {
        self.transition(Failed);
        self.error = Some(code.into());
    }
    fn blocked(&mut self, blockers: &[String]) {
        if self.mode == "now" {
            self.fail("busy");
        } else {
            self.transition(WaitingForIdle);
        }
        self.blockers = blockers.to_vec();
    }
    fn report(&self) -> Value {
        self.report_for(self.request_id)
    }

    // Several independently confirmed requests may join one operation.
    // Echo the caller's id and plan on lookup without changing the owner.
    fn report_for(&self, request_id: Uuid) -> Value {
        let plan_id = self
            .requests
            .get(&request_id)
            .copied()
            .unwrap_or(self.plan.id);
        let t = &self.plan.target;
        json!({
            "schema":1, "requestId":request_id,"operationId":self.id,
            "planId":plan_id,"targetDigest":t.archive_sha256, "targetVersion":t.version,
            "version":t.version,"buildId":t.build_id,"expectedBuildId":self.plan.from.build_id,
            "mode":self.mode,"state":self.state,"phase":self.state,"canCancel":self.state.cancellable(),
            "createdAt":self.created_at,"updatedAt":self.updated_at,"blockers":self.blockers,
            "error":self.error,"terminal":self.state.terminal()||self.state==NeedsRecovery
        })
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Journal {
    schema: u32,
    instance_id: Uuid,
    highest: u64,
    head: Option<Target>,
    plans: Vec<Plan>,
    operations: Vec<Operation>,
}

impl Journal {
    fn active_mut(&mut self, id: Uuid) -> Result<&mut Operation> {
        self.operations
            .last_mut()
            .filter(|op| op.id == id && !op.state.terminal())
            .context("updateConflict")
    }
    fn advance(&mut self, target: &Target) -> Result<()> {
        ensure!(
            target.sequence > self.highest
                || target.sequence == self.highest && self.head.as_ref() == Some(target),
            "staleMetadata"
        );
        self.highest = target.sequence;
        self.head = Some(target.clone());
        // Freshly signed expiry/sequence changes do not alter the approved
        // artifact. A revocation or any compatibility change never inherits
        // an earlier approval.
        if let Some(op) = self.operations.last_mut()
            && op.state.cancellable()
        {
            if !target.revoked && target.same_release(&op.plan.target) {
                op.plan.target = target.clone();
            } else {
                op.fail(if target.revoked {
                    "updateRevoked"
                } else {
                    "targetChanged"
                });
            }
        }
        Ok(())
    }
}

struct Locked<'a> {
    root: &'a Path,
    journal: Journal,
    previous: Option<(Uuid, Phase)>,
    _guard: File,
}

impl<'a> Locked<'a> {
    fn open(root: &'a Path) -> Result<Self> {
        let dir = root.join("updates");
        ensure!(dir.symlink_metadata()?.is_dir(), "invalidUpdateDirectory");
        let mut options = File::options();
        options.create(true).truncate(false).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let guard = options.open(dir.join("journal.lock"))?;
        guard.lock()?;
        let instance_id = Config::load(root)?.instance_id;
        let file = dir.join("journal.json");
        let journal = if file.try_exists()? {
            let meta = file.symlink_metadata()?;
            ensure!(
                meta.is_file() && meta.len() <= 16 * 1024 * 1024,
                "invalidUpdateJournal"
            );
            let journal: Journal =
                serde_json::from_slice(&fs::read(file)?).context("invalidUpdateJournal")?;
            ensure!(
                journal.schema == 1 && journal.instance_id == instance_id,
                "instanceMismatch"
            );
            journal
        } else {
            Journal {
                schema: 1,
                instance_id,
                ..Default::default()
            }
        };
        Ok(Self {
            root,
            previous: journal.operations.last().map(|op| (op.id, op.state)),
            journal,
            _guard: guard,
        })
    }

    fn save(&self) -> Result<()> {
        let dir = self.root.join("updates");
        let marker = dir.join("pending");
        let active = self
            .journal
            .operations
            .last()
            .is_some_and(|op| !op.state.terminal());
        // Marker is a hint only. Persist before acceptance, unlink only after
        // the terminal journal commit. A crash can cause an extra poll only.
        if active && !marker.try_exists()? {
            replace(&marker, &1)?;
        }
        ensure!(
            serde_json::to_vec(&self.journal)?.len() <= 16 * 1024 * 1024,
            "updateJournalFull"
        );
        replace(&dir.join("journal.json"), &self.journal)?;
        // Log only durable phase changes. Idle polling, blocker counts
        // changing and repeated approvals must not produce phase events.
        if let Some(op) = self.journal.operations.last()
            && self.previous != Some((op.id, op.state))
        {
            op.log_phase();
        }
        if !active {
            let _ = fs::remove_file(marker);
        }
        Ok(())
    }
}

pub fn pending(root: &Path) -> bool {
    root.join("updates/pending").exists()
}

pub fn verifying(root: &Path) -> bool {
    // pending is an advisory scheduler hint. Losing it must never open
    // business admission while a candidate is still unverified.
    if matches!(root.join("updates/journal.json").try_exists(), Ok(false)) {
        return pending(root);
    }
    if !root.join("updates").is_dir() {
        return true;
    }
    Locked::open(root)
        .map(|l| {
            l.journal
                .operations
                .last()
                .is_some_and(|op| !op.state.terminal() && !op.state.cancellable())
        })
        .unwrap_or(true)
}

// rename can succeed just before fsync reports failure. Do not resume
// traffic on the old worker until that ambiguity has been resolved.
pub fn reconcile_arm(root: &Path, id: Uuid) -> Result<bool> {
    let lock = Locked::open(root)?;
    if let Some(op) = lock.journal.operations.last()
        && op.state == Switching
    {
        ensure!(op.id == id, "inconsistentSelection");
        lock.save()?;
        return Ok(true);
    }
    Ok(false)
}

fn baseline(root: &Path) -> Result<Selection> {
    let (selection, _) = Selection::current(root)?;
    ensure!(
        selection.version == VERSION && selection.build_id == BUILD,
        "baselineChanged"
    );
    Ok(selection)
}

pub fn check(root: &Path) -> Result<Value> {
    let from = baseline(root)?;
    let target = Target::read(root)?;
    let mut lock = Locked::open(root)?;
    let journal = &mut lock.journal;
    journal.advance(&target)?;
    let checked = now();
    journal
        .plans
        .retain(|p| p.expires_at > checked && p.target == target && p.from == from);
    if target.revoked
        || !target.compatible()
        || target.source_version != from.version
        || target.source_build_id != from.build_id
    {
        lock.save()?;
        if target.revoked {
            bail!("updateRevoked");
        }
        if target.selection() == from {
            return Ok(
                json!({"schema":1,"latestPublished":target.version,"latestEligible":null,
                "checkedAt":checked,"expectedBuildId":BUILD,"planId":null,"blockers":[]}),
            );
        }
        bail!("incompatibleUpdate");
    }
    // Publish a plan only for a schema the current rollback path can read.
    // The consistent backup checks it again after drain.
    if recovery::migration_count(root).ok() != Some(target.database_migrations) {
        journal.plans.clear();
        lock.save()?;
        bail!("incompatibleUpdate");
    }
    let plan = if let Some(plan) = journal.plans.last() {
        plan.clone()
    } else {
        let plan = Plan {
            id: Uuid::new_v4(),
            expires_at: target.expires_at.min(checked + 600),
            target: target.clone(),
            from,
        };
        journal.plans.push(plan.clone());
        plan
    };
    lock.save()?;
    Ok(
        json!({"schema":1,"planId":plan.id,"expectedBuildId":BUILD,"targetDigest":target.archive_sha256,
        "version":target.version,"targetVersion":target.version,"buildId":target.build_id,
        "latestPublished":target.version,"latestEligible":target.version,"checkedAt":checked,
        "expiresAt":plan.expires_at,"blockers":[]}),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn apply(
    root: &Path,
    request_id: Uuid,
    plan_id: Uuid,
    target_digest: &str,
    mode: &str,
    blockers: &[String],
    target_version: &str,
    expected_build_id: &str,
    owner: &str,
) -> Result<Value> {
    ensure!(
        !request_id.is_nil() && matches!(mode, "now" | "whenIdle") && crate::valid_id(owner),
        "invalidRequest"
    );
    let mut lock = Locked::open(root)?;
    let journal = &mut lock.journal;
    if let Some(op) = journal
        .operations
        .iter()
        .find(|o| o.requests.contains_key(&request_id))
    {
        ensure!(
            op.requests.get(&request_id) == Some(&plan_id)
                && op.mode == mode
                && op.plan.target.version == target_version
                && op.plan.from.build_id == expected_build_id
                && op.plan.target.archive_sha256 == target_digest,
            "updateConflict"
        );
        return Ok(op.report_for(request_id));
    }
    let plan = journal
        .plans
        .iter()
        .find(|p| p.id == plan_id)
        .context("unknownPlan")?
        .clone();
    ensure!(plan.expires_at > now(), "planExpired");
    ensure!(
        plan.target.archive_sha256 == target_digest
            && plan.target.version == target_version
            && plan.from.build_id == expected_build_id
            && journal.head.as_ref() == Some(&plan.target)
            && plan.from.build_id == BUILD
            && plan.from.version == VERSION,
        "updateConflict"
    );
    if let Some(op) = journal
        .operations
        .last_mut()
        .filter(|op| !op.state.terminal())
    {
        ensure!(
            op.state != NeedsRecovery
                && op.mode == mode
                && op.plan.target.same_release(&plan.target)
                && op.plan.from == plan.from,
            "updateConflict"
        );
        ensure!(op.requests.len() < 2048, "updateJournalFull");
        op.requests.insert(request_id, plan_id);
        let value = op.report_for(request_id);
        lock.save()?;
        return Ok(value);
    }
    ensure!(mode == "whenIdle" || blockers.is_empty(), "busy");
    let created = now();
    let op = Operation {
        id: Uuid::new_v4(),
        request_id,
        requests: BTreeMap::from([(request_id, plan_id)]),
        plan,
        mode: mode.into(),
        state: if mode == "whenIdle" {
            WaitingForIdle
        } else {
            Staging
        },
        created_at: created,
        updated_at: created,
        retry_at: 0,
        blockers: blockers.to_vec(),
        error: None,
        backup: None,
    };
    let value = op.report();
    // A crash before the journal commit may orphan an unreferenced UUID.
    // The opposite order could let a retry substitute a different owner.
    let path = root.join("updates").join(format!("{}.owner", op.id));
    let mut record = new_private(&path)?;
    record.write_all(owner.as_bytes())?;
    record.sync_all()?;
    sync_dir(path.parent().unwrap())?;
    journal.operations.push(op);
    lock.save()?;
    Ok(value)
}

pub fn get(root: &Path, operation_id: Option<Uuid>, request_id: Option<Uuid>) -> Result<Value> {
    let lock = Locked::open(root)?;
    let op = lock.journal.operations.iter().rev().find(|op| {
        operation_id.is_none_or(|id| op.id == id)
            && request_id.is_none_or(|id| op.requests.contains_key(&id))
    });
    match op {
        Some(op) => Ok(op.report_for(request_id.unwrap_or(op.request_id))),
        None if operation_id.is_none() && request_id.is_none() => {
            Ok(json!({"schema":1,"state":"idle","phase":"idle","canCancel":false,"terminal":true}))
        }
        _ => bail!("unknownOperation"),
    }
}

pub fn cancel(root: &Path, operation_id: Uuid) -> Result<Value> {
    cancel_with_reason(root, operation_id, None)
}

pub fn revoke_reservation(root: &Path, operation_id: Uuid) -> Result<Value> {
    cancel_with_reason(root, operation_id, Some("credentialRevoked"))
}

fn cancel_with_reason(root: &Path, operation_id: Uuid, reason: Option<&str>) -> Result<Value> {
    let mut lock = Locked::open(root)?;
    let op = lock
        .journal
        .operations
        .iter_mut()
        .find(|op| op.id == operation_id)
        .context("unknownOperation")?;
    if op.state == Cancelled {
        return Ok(op.report());
    }
    ensure!(op.state.cancellable(), "tooLate");
    op.transition(Cancelled);
    op.error = reason.map(String::from);
    let value = op.report();
    lock.save()?;
    Ok(value)
}

fn prepare(root: &Path, plan: &Plan) -> Result<()> {
    let target = Target::read(root)?;
    {
        let mut lock = Locked::open(root)?;
        lock.journal.advance(&target)?;
        lock.save()?;
    }
    ensure!(
        !target.revoked && target.same_release(&plan.target),
        "targetChanged"
    );
    ensure!(target.compatible(), "incompatibleUpdate");
    ensure!(baseline(root)? == plan.from, "baselineChanged");
    target.install(root)?;
    Ok(())
}

fn staging_error(code: &str) -> &'static str {
    [
        "invalidSignature",
        "targetChanged",
        "staleMetadata",
        "baselineChanged",
        "invalidArchive",
        "candidateSelfTestFailed",
        "incompatibleUpdate",
        "expiredUpdate",
        "damagedCandidate",
        "updateSourceUnavailable",
        "insufficientSpace",
        "backupFailed",
    ]
    .into_iter()
    .find(|&known| known == code)
    .unwrap_or("stagingFailed")
}

fn failure(op: &mut Operation, error: &anyhow::Error) {
    let code = error.to_string();
    if code == "updateSourceUnavailable" && op.mode == "whenIdle" {
        op.blocked(&["updateSourceUnavailable".into()]);
        op.retry_at = now() + 30;
    } else {
        op.fail(staging_error(&code));
    }
}

pub fn stage(root: &Path, blockers: &[String]) -> Result<Option<Uuid>> {
    let (id, plan) = {
        let mut lock = Locked::open(root)?;
        let Some(op) = lock.journal.operations.last_mut() else {
            return Ok(None);
        };
        if !op.state.cancellable() || op.retry_at > now() {
            return Ok(None);
        }
        if !blockers.is_empty() {
            if op.state != WaitingForIdle || op.blockers != blockers {
                op.blocked(blockers);
                lock.save()?;
            }
            return Ok(None);
        }
        op.transition(Staging);
        let result = (op.id, op.plan.clone());
        lock.save()?;
        result
    };
    let result = prepare(root, &plan);
    let mut lock = Locked::open(root)?;
    let Ok(op) = lock.journal.active_mut(id) else {
        return Ok(None);
    };
    if op.state != Staging {
        return Ok(None);
    }
    match result {
        Ok(()) => op.transition(Draining),
        Err(error) => failure(op, &error),
    }
    let staged = op.state == Draining;
    lock.save()?;
    Ok(staged.then_some(id))
}

pub fn arm(root: &Path, operation_id: Uuid, blockers: &[String]) -> Result<bool> {
    let plan = {
        let mut lock = Locked::open(root)?;
        let Ok(op) = lock.journal.active_mut(operation_id) else {
            return Ok(false);
        };
        if op.state != Draining {
            return Ok(false);
        }
        if !blockers.is_empty() {
            op.blocked(blockers);
            lock.save()?;
            return Ok(false);
        }
        op.transition(BackingUp);
        let plan = op.plan.clone();
        lock.save()?;
        plan
    };
    let result = (|| {
        prepare(root, &plan)?;
        recovery::backup(root, operation_id, plan.target.database_migrations).map_err(|e| {
            if e.to_string() == "insufficientSpace" {
                e
            } else {
                e.context("backupFailed")
            }
        })
    })();
    let mut lock = Locked::open(root)?;
    let current = lock
        .journal
        .head
        .as_ref()
        .is_some_and(|t| !t.revoked && t.same_release(&plan.target) && t.expires_at > now());
    let Ok(op) = lock.journal.active_mut(operation_id) else {
        return Ok(false);
    };
    if op.state != BackingUp {
        return Ok(false);
    }
    match result {
        Ok(snapshot) if current => {
            op.backup = Some(snapshot);
            op.transition(Switching);
        }
        Ok(_) => op.fail("targetChanged"),
        Err(error) => failure(op, &error),
    }
    let armed = op.state == Switching;
    lock.save()?;
    Ok(armed)
}

#[cfg(all(test, unix, any(target_os = "linux", target_os = "macos")))]
mod tests;
