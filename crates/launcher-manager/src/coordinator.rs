//! One scheduler per host. Only this task can arm a switch. No polling or
//! remote metadata fetch is needed when the host has no accepted operation.
use crate::{
    Host,
    access::{self, Identity},
    worker::Endpoint,
};
use anyhow::{Context, Result, bail, ensure};
use launcher_client::management::{Action, MANAGEMENT_VERSION, Reply, Request};
use launcher_diagnostics::Event;
use launcher_manager::{BUILD, VERSION, updates};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::time::sleep;
use uuid::Uuid;

pub async fn blocking<T: Send + 'static>(
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(job).await?
}

fn owner_path(root: &Path, id: Uuid) -> PathBuf {
    root.join("updates").join(format!("{id}.owner"))
}

pub(super) fn active_owner(root: &Path) -> Result<Option<String>> {
    if !root.join("updates/journal.json").try_exists()? {
        return Ok(None);
    }
    let value = updates::get(root, None, None)?;
    if value["canCancel"] != true {
        return Ok(None);
    }
    let owner = launcher_manager::read_private(&owner_path(root, id_of(&value)?))?;
    Ok(Some(String::from_utf8(owner)?))
}

pub(super) fn public_error(error: &anyhow::Error) -> &'static str {
    // Never copy arbitrary paths, registry responses or credentials to the wire.
    match error.to_string().as_str() {
        "unauthorized" => "unauthorized",
        "busy" => "busy",
        "stalePlan" | "planExpired" | "unknownPlan" | "baselineChanged" => "stalePlan",
        "updateConflict" | "inviteConflict" | "credentialConflict" => "updateConflict",
        "tooLate" => "tooLate",
        "unknownOperation" => "unknownOperation",
        "invalidRequest" | "invalidCredential" => "invalidRequest",
        "deviceLimit" => "deviceLimit",
        "updateSourceUnavailable" => "updateSourceUnavailable",
        "insufficientSpace" => "insufficientSpace",
        "incompatibleUpdate" | "unsupportedPlatform" => "incompatible",
        "targetChanged" | "updateRevoked" | "staleMetadata" => "targetChanged",
        "needsRecovery" => "needsRecovery",
        _ => "verificationFailed",
    }
}

fn blockers(raw: &[String]) -> Value {
    Value::Array(
        raw.iter()
            .map(|v| {
                let (kind, n) = v.split_once(':').unwrap_or((v, "1"));
                json!({"kind":kind,"count":n.parse::<usize>().unwrap_or(1)})
            })
            .collect(),
    )
}

pub fn report(result: Result<Value>, id: Uuid) -> Value {
    let mut value = match result {
        Ok(value) => value,
        Err(error) => json!({"error":{"code":public_error(&error)}}),
    };
    if let Some(list) = value.get("blockers").and_then(|v| v.as_array()) {
        let raw: Vec<_> = list
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        if !raw.is_empty() {
            value["blockers"] = blockers(&raw);
        }
    }
    value["instanceId"] = json!(id);
    value["schema"] = json!(1);
    value
}

fn id_of(value: &Value) -> Result<Uuid> {
    Uuid::parse_str(value["operationId"].as_str().context("invalidRequest")?)
        .context("invalidRequest")
}

impl Host {
    pub fn endpoint(&self) -> Option<Endpoint> {
        self.worker.borrow().clone()
    }

    async fn blockers(&self) -> Vec<String> {
        if self.maintenance.load(Ordering::Acquire) {
            return vec!["maintenance:1".into()];
        }
        if let Some(endpoint) = self.endpoint() {
            if let Ok(result) = endpoint.control("inspect").await {
                return result;
            }
        }
        vec!["workerUnavailable:1".into()]
    }

    pub async fn action(&self, user: Identity, action: Action) -> Result<Value> {
        let root = self.root.clone();
        let auth = self.access.clone();
        match action {
            Action::GetStatus | Action::RedeemInvite { .. } => bail!("invalidRequest"),
            Action::GetUpdate {
                operation_id,
                request_id,
            } => blocking(move || updates::get(&root, operation_id, request_id)).await,
            Action::CancelUpdate {
                operation_id,
                request_id,
            } => {
                let _cancel = self.cancel.lock().await;
                ensure!(!request_id.is_nil(), "invalidRequest");
                blocking(move || {
                    ensure!(auth.valid(&user.id), "unauthorized");
                    let marker = root.join("updates").join(format!("{request_id}.cancel"));
                    if marker.try_exists()? {
                        ensure!(
                            launcher_manager::read_private(&marker)? == operation_id.as_bytes(),
                            "updateConflict"
                        );
                    } else {
                        // Bind the cancellation id before committing the operation.
                        updates::get(&root, Some(operation_id), None)?;
                        access::private_write(&marker, operation_id.as_bytes())?;
                    }
                    match updates::cancel(&root, operation_id) {
                        Err(e) if e.to_string() == "tooLate" => {
                            let mut result = updates::get(&root, Some(operation_id), None)?;
                            result["error"] = json!({"code":"tooLate"});
                            Ok(result)
                        }
                        other => other,
                    }
                })
                .await
            }
            Action::CheckUpdate { target_version } => {
                let id = self.config.instance_id;
                let mut plan = blocking(move || {
                    let mut plan = updates::check(&root)?;
                    plan["update"] = report(Ok(updates::get(&root, None, None)?), id);
                    Ok(plan)
                })
                .await?;
                if target_version.is_some_and(|v| plan["targetVersion"] != v) {
                    bail!("incompatibleUpdate");
                }
                let reasons = self.blockers().await;
                let available = plan["latestEligible"].is_string();
                plan["updateAvailable"] = json!(available);
                let live = match self.endpoint() {
                    Some(endpoint) => endpoint.probe().await.ok(),
                    None => None,
                };
                plan["runningVersion"] =
                    json!(live.as_ref().and_then(|v| v.release_version.as_ref()));
                plan["canApplyNow"] = json!(available && live.is_some() && reasons.is_empty());
                plan["canSchedule"] = json!(available && !self.maintenance.load(Ordering::Acquire));
                plan["blockers"] = blockers(&reasons);
                Ok(plan)
            }
            Action::ApplyUpdate {
                request_id,
                plan_id,
                target_digest,
                target_version,
                expected_build_id,
                mode,
            } => {
                let _guard = self.authorization.lock().await;
                let reasons = self.blockers().await;
                let shown = blockers(&reasons);
                let result = blocking(move || {
                    ensure!(auth.valid(&user.id), "unauthorized");
                    updates::apply(
                        &root,
                        request_id,
                        plan_id,
                        &target_digest,
                        &mode,
                        &reasons,
                        &target_version,
                        &expected_build_id,
                        &user.id,
                    )
                })
                .await;
                self.scheduler.notify_one();
                match result {
                    Err(e) if e.to_string() == "busy" => {
                        Ok(json!({"error":{"code":"busy"},"blockers":shown}))
                    }
                    other => other,
                }
            }
            other => {
                let _guard = self.authorization.lock().await;
                // Serialize credential changes with cancellation, without
                // making cancel wait for the download or database backup.
                let _credentials = self.cancel.lock().await;
                ensure!(!self.maintenance.load(Ordering::Acquire), "busy");
                blocking(move || match other {
                    Action::CreateInvite { code } => auth.invite(&user, &code),
                    Action::ListDevices => auth.list(&user),
                    Action::RevokeDevice { device_id } => auth.revoke(&user, device_id),
                    Action::RotateToken { credential } => auth.rotate(&user, &credential),
                    _ => bail!("invalidRequest"),
                })
                .await
            }
        }
    }

    async fn authenticated_status(&self, epoch: Option<Uuid>) -> bool {
        let path = self.root.join("token");
        let Ok(token) =
            blocking(move || Ok(String::from_utf8(launcher_manager::read_private(&path)?)?)).await
        else {
            return false;
        };
        for _ in 0..4 {
            let request = Request {
                management_protocol: MANAGEMENT_VERSION,
                instance_id: Some(self.config.instance_id),
                token: token.trim_end_matches(['\r', '\n']).to_owned(),
                action: Action::GetStatus,
            };
            match crate::gateway::manage(self, request).await {
                Reply::Status(s) => {
                    return epoch.is_some()
                        && s.epoch == epoch
                        && s.instance_id == Some(self.config.instance_id)
                        && s.running_version.as_deref() == Some(VERSION)
                        && s.build_id.as_deref() == Some(BUILD)
                        && s.manager_version.as_deref() == Some(VERSION)
                        && s.manager_build_id.as_deref() == Some(BUILD)
                        && s.server_cli_version.as_deref() == Some(VERSION)
                        && s.server_cli_build_id.as_deref() == Some(BUILD);
                }
                Reply::Result(value) if value["error"]["code"] == "busy" => {
                    sleep(Duration::from_millis(200)).await
                }
                _ => return false,
            }
        }
        false
    }

    // Candidate processes cannot forward business connections until this
    // startup has passed its own CLI, TLS, database and worker checks.
    pub async fn validate_startup(&self, ready: bool) -> Result<bool> {
        let root = self.root.clone();
        if !blocking(move || Ok(updates::verifying(&root))).await? {
            return Ok(true);
        }
        let mut healthy = ready;
        let mut epoch = None;
        for n in 0..=10 {
            if !healthy {
                break;
            }
            if n > 0 {
                sleep(Duration::from_secs(1)).await;
            }
            let Some(endpoint) = self.endpoint() else {
                healthy = false;
                break;
            };
            match endpoint.probe().await {
                Ok(info) if epoch.is_none() || epoch == info.epoch => epoch = info.epoch,
                _ => healthy = false,
            }
        }
        let healthy = healthy && self.authenticated_status(epoch).await;
        let root = self.root.clone();
        let (accepted, committing) = blocking(move || {
            let accepted = updates::health(&root, healthy)?;
            Ok((accepted, accepted && updates::verifying(&root)))
        })
        .await?;
        if committing {
            // The durable committing marker now forbids automatic rollback.
            self.maintenance.store(false, Ordering::Release);
            let healthy = self.authenticated_status(epoch).await;
            let root = self.root.clone();
            if let Err(e) = blocking(move || updates::finish_commit(&root, healthy)).await {
                self.maintenance.store(true, Ordering::Release);
                return Err(e);
            }
        }
        Ok(accepted)
    }

    async fn prepare_switch(&self) -> Result<bool> {
        // Revoke an abandoned reservation even while the service remains
        // busy, or while the signed mirror is unreachable.
        let root = self.root.clone();
        let auth = self.access.clone();
        let cancelled = blocking(move || {
            let current = updates::get(&root, None, None)?;
            if current["canCancel"] == true {
                let id = id_of(&current)?;
                let owner = launcher_manager::read_private(&owner_path(&root, id))
                    .ok()
                    .and_then(|s| String::from_utf8(s).ok());
                if !owner.is_some_and(|s| auth.reservation_valid(&s)) {
                    updates::revoke_reservation(&root, id)?;
                    return Ok(true);
                }
            }
            Ok(false)
        })
        .await?;
        if cancelled {
            return Ok(false);
        }
        let root = self.root.clone();
        let reasons = self.blockers().await;
        let Some(id) = blocking(move || updates::stage(&root, &reasons)).await? else {
            return Ok(false);
        };
        let _guard = self.authorization.lock().await;
        let auth = self.access.clone();
        let root = self.root.clone();
        let allowed = blocking(move || {
            let owner = launcher_manager::read_private(&owner_path(&root, id))
                .ok()
                .and_then(|s| String::from_utf8(s).ok());
            if owner.as_ref().is_some_and(|s| auth.reservation_valid(s)) {
                return Ok(true);
            }
            updates::revoke_reservation(&root, id)?;
            Ok(false)
        })
        .await?;
        if !allowed {
            return Ok(false);
        }
        self.maintenance.store(true, Ordering::Release);
        let endpoint = self.endpoint();
        let reasons = if let Some(ep) = &endpoint {
            ep.control("drain")
                .await
                .unwrap_or_else(|_| vec!["workerUnavailable:1".into()])
        } else {
            vec!["workerUnavailable:1".into()]
        };
        let root = self.root.clone();
        let mut armed = blocking(move || updates::arm(&root, id, &reasons)).await;
        if let Err(error) = &armed {
            super::failure("manager.update_arm_failed", "arm", error).warn();
            loop {
                let root = self.root.clone();
                match blocking(move || updates::reconcile_arm(&root, id)).await {
                    Ok(true) => {
                        armed = Ok(true);
                        break;
                    }
                    Ok(false) => break,
                    Err(_) => {
                        eprintln!("Launcher update journal unavailable. Admission remains closed.");
                        sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        }
        if matches!(armed, Ok(true)) {
            eprintln!("Launcher verified and armed operation {id} from {BUILD}");
            return Ok(true);
        }
        if let Some(ep) = endpoint {
            // A lost acknowledgement must not leave the worker frozen.
            for _ in 0..3 {
                if ep.control("resume").await.is_ok() {
                    break;
                }
                sleep(Duration::from_millis(200)).await;
            }
        }
        self.maintenance.store(false, Ordering::Release);
        armed
    }

    pub async fn run_updates(self: Arc<Self>) -> Result<()> {
        loop {
            self.scheduler.notified().await;
            let mut last_error = None;
            loop {
                let root = self.root.clone();
                if !blocking(move || Ok(updates::pending(&root))).await? {
                    break;
                }
                // Yield the initial acknowledgement to the caller before
                // interrupting the listener. The durable journal is authoritative.
                sleep(Duration::from_millis(500)).await;
                match self.prepare_switch().await {
                    Ok(true) => return Ok(()),
                    Ok(false) => {
                        last_error = None;
                        sleep(Duration::from_secs(1)).await;
                    }
                    Err(error) => {
                        let code = public_error(&error);
                        if last_error.replace(code) != Some(code) {
                            let mut event = Event::new("manager.update_paused");
                            event.cause = Some(code);
                            event.warn();
                        }
                        eprintln!("Launcher update paused ({code})");
                        sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        }
    }
}
