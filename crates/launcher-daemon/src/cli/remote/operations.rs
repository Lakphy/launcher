//! Management v1 commands always operate on an authenticated, pinned remote.
use super::*;
use launcher_client::profiles::{RemoteProfile, read_private};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashMap, io::IsTerminal, process::ExitCode, time::Instant};
use std::{fs::File, io::Write, path::Path};
use uuid::Uuid;

#[derive(Default)]
struct Options<'a>(HashMap<&'a str, &'a str>);

impl<'a> Options<'a> {
    fn parse(args: &'a [String]) -> Result<Self> {
        let mut args = args.iter().map(String::as_str);
        let mut flags = Self::default();
        while let Some(key) = args.next() {
            let value = match key {
                "--yes" | "--check" | "--when-idle" | "--wait" | "--no-wait" => "",
                "--session-id" | "--revision" | "--to" | "--out" | "--device-id"
                | "--operation-id" | "--request-id" | "--invite-file" | "--token-file" => args
                    .next()
                    .filter(|s| !s.is_empty() && !s.starts_with('-'))
                    .context("missing option value")?,
                _ => bail!("invalid remote option (use --help)"),
            };
            ensure!(flags.0.insert(key, value).is_none(), "duplicate option");
        }
        Ok(flags)
    }
    fn only(&self, allowed: &[&str]) -> Result<()> {
        ensure!(
            self.0.keys().all(|key| allowed.contains(key)),
            "unexpected option (use --help)"
        );
        Ok(())
    }
    fn has(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }
    fn get(&self, key: &str) -> Result<&'a str> {
        self.0
            .get(key)
            .copied()
            .with_context(|| format!("{key} is required"))
    }
    fn id(&self, key: &str) -> Result<Option<Uuid>> {
        self.0
            .get(key)
            .map(|v| {
                Uuid::parse_str(v)
                    .ok()
                    .filter(|id| !id.is_nil())
                    .context("expected a nonzero UUID")
            })
            .transpose()
    }
}

fn secret() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

// Persist before sending a new credential. If a response is lost, the client
// can still recover it. Never truncate an existing file or follow a symlink.
fn write_new(path: &Path, data: &[u8]) -> Result<()> {
    ensure!(path.is_absolute(), "expected a new absolute file path");
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .context("cannot create new private file")?;
    file.write_all(data)?;
    file.sync_all()?;
    #[cfg(unix)]
    File::open(path.parent().context("missing parent directory")?)?.sync_all()?;
    Ok(())
}

struct Remote {
    profile: SavedRemote,
    instance: Uuid,
    token: String,
}
impl Remote {
    fn call(&self, action: Value) -> Result<Value, ProbeError> {
        management::action(
            &self.profile.address,
            &self.token,
            self.instance,
            action,
            Duration::from_secs(20),
        )
    }

    fn update(&self, name: &str, opt: &Options<'_>, output_json: bool) -> Result<Value> {
        if opt.has("--check") {
            opt.only(&["--check", "--to"])?;
            return Ok(self.call(json!({"type":"checkUpdate","targetVersion":opt.0.get("--to")}))?);
        }
        opt.only(&[
            "--to",
            "--request-id",
            "--yes",
            "--when-idle",
            "--wait",
            "--no-wait",
        ])?;
        ensure!(
            !(opt.has("--wait") && opt.has("--no-wait")),
            "choose one wait mode"
        );
        let target = opt.get("--to")?;
        let interactive = !output_json && std::io::stdin().is_terminal() && !opt.has("--yes");
        let request_id = match opt.id("--request-id")? {
            Some(id) if opt.has("--yes") || interactive => id,
            None if interactive => Uuid::new_v4(),
            _ => bail!("noninteractive update requires --yes and --request-id UUID"),
        };
        let mut idle = opt.has("--when-idle");
        let lookup = json!({"type":"getUpdate","requestId":request_id});
        let mut outcome = self.call(lookup.clone())?;
        if outcome["error"]["code"] == "unknownOperation" {
            let plan = self.call(json!({"type":"checkUpdate","targetVersion":target}))?;
            if plan["error"].is_object() {
                return Ok(plan);
            }
            ensure!(
                plan["targetVersion"] == target
                    && plan["planId"].is_string()
                    && plan["targetDigest"].is_string()
                    && plan["expectedBuildId"].is_string(),
                "invalid update plan"
            );
            if interactive {
                let status = management::status(
                    &self.profile.address,
                    &self.token,
                    Some(self.instance),
                    Duration::from_secs(5),
                )?;
                eprintln!(
                    "Instance {} ({name})\nManager {} / daemon {} / server CLI {} → {target}\nPackage {}\nAll three programs will restart. A failed health check before writes reopens the previous release if safe.",
                    self.instance,
                    status.manager_version.as_deref().unwrap_or("?"),
                    status.running_version.as_deref().unwrap_or("?"),
                    status.server_cli_version.as_deref().unwrap_or("?"),
                    plan["targetDigest"]
                );
                if !idle && plan["canApplyNow"] != true {
                    eprintln!("Blocked by {}", plan["blockers"]);
                    if plan["canSchedule"] != true {
                        return Ok(
                            json!({"schema":1,"error":{"code":"busy"},"blockers":plan["blockers"]}),
                        );
                    }
                    idle = true;
                }
                eprint!("Apply {}? [y/N] ", if idle { "when idle" } else { "now" });
                std::io::stderr().flush()?;
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    return Ok(json!({"schema":1,"state":"cancelled"}));
                }
            }
            let apply = json!({"type":"applyUpdate","requestId":request_id,"mode":if idle{"whenIdle"}else{"now"},
                "planId":plan["planId"],"targetDigest":plan["targetDigest"],"targetVersion":target,"expectedBuildId":plan["expectedBuildId"]});
            if interactive {
                let path =
                    profile_path(name)?.with_file_name(format!("{name}.{request_id}.request"));
                if path.try_exists()? {
                    ensure!(
                        serde_json::from_slice::<Value>(&read_private(&path)?)? == apply,
                        "saved request does not match this plan"
                    );
                } else {
                    write_new(&path, &serde_json::to_vec(&apply)?)?;
                }
                eprintln!(
                    "Request {request_id}. Resume with remote update-status {name} --request-id {request_id}"
                );
            }
            outcome = match self.call(apply) {
                Ok(value) => value,
                Err(ProbeError::Connection | ProbeError::Timeout | ProbeError::InvalidResponse) => {
                    Value::Null
                }
                Err(e) => return Err(e.into()),
            };
        }
        let deadline = Instant::now() + Duration::from_secs(180);
        let wait = opt.has("--wait") || (!idle && !opt.has("--no-wait"));
        loop {
            if !outcome.is_null() && outcome["error"]["code"] != "unknownOperation" {
                if outcome["error"].is_object() {
                    return Ok(outcome);
                }
                if outcome["targetVersion"] != target
                    || outcome["mode"] != if idle { "whenIdle" } else { "now" }
                {
                    return Ok(
                        json!({"schema":1,"error":{"code":"updateConflict"},"requestId":request_id}),
                    );
                }
                if !wait || outcome["terminal"] == true {
                    return Ok(outcome);
                }
            }
            if Instant::now() >= deadline
                || (!wait && outcome["error"]["code"] == "unknownOperation")
            {
                return Ok(
                    json!({"schema":1,"error":{"code":"resultUnknown"},"requestId":request_id,"operationId":outcome["operationId"]}),
                );
            }
            std::thread::sleep(Duration::from_millis(750));
            match self.call(lookup.clone()) {
                Ok(result) => outcome = result,
                Err(ProbeError::Connection | ProbeError::Timeout | ProbeError::InvalidResponse) => {
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

fn review_or_resolve(command: &str, name: &str, opt: Options<'_>) -> Result<Value> {
    use launcher_client::Command;
    let session = opt.id("--session-id")?.unwrap_or_default();
    let command = if command == "review" {
        opt.only(&["--session-id"])?;
        Command::ReviewOperations
    } else {
        opt.only(&["--session-id", "--operation-id", "--revision", "--yes"])?;
        ensure!(
            opt.has("--yes") && !session.is_nil(),
            "resolution requires --session-id and --yes after manual review"
        );
        Command::ResolveOperation {
            operation_id: opt
                .id("--operation-id")?
                .context("--operation-id required")?,
            expected_revision: opt.get("--revision")?.parse().context("invalid revision")?,
        }
    };
    // These commands touch the worker's database. Include the store pin
    // learned by the desktop even for legacy CLI files without a storeId.
    let profile = RemoteProfile::named(name)?;
    let instance = profile.instance_id.context(ProbeError::NotManaged)?;
    let token = profile.secret()?;
    let status = management::status(
        &profile.address,
        &token,
        Some(instance),
        Duration::from_secs(5),
    )?;
    let client = DaemonClient::connect_with_pins(
        &profile.address,
        token,
        Vec::new(),
        Some(instance),
        profile.store_id,
    )
    .map_err(|err| {
        err.downcast::<ProbeError>()
            .unwrap_or(ProbeError::Connection)
    })?;
    let info = client.daemon_info();
    ensure!(
        info.epoch.is_some()
            && status.epoch == info.epoch
            && info.capabilities.iter().any(|s| s == "operationReview"),
        ProbeError::Protocol
    );
    // Persist or recheck the binding before issuing any business request.
    profile.bind(status.instance_id, info.store_id)?;
    let response = client.request(session, Uuid::new_v4(), command);
    let mut result = serde_json::to_value(response?)?;
    result["schema"] = json!(1);
    result["instanceId"] = json!(instance);
    Ok(result)
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Invitation {
    address: String,
    instance_id: Uuid,
    code: String,
}
fn run_command(command: &str, name: &str, opt: Options<'_>, output_json: bool) -> Result<Value> {
    if matches!(command, "review" | "resolve") {
        return review_or_resolve(command, name, opt);
    }
    if command == "pair" {
        let path = profile_path(name)?;
        opt.only(&["--invite-file", "--token-file"])?;
        ensure!(!path.try_exists()?, "remote name already exists");
        let invite: Invitation =
            serde_json::from_slice(&read_private(Path::new(opt.get("--invite-file")?))?)
                .context("invalid invitation")?;
        DaemonClient::validate_address(&invite.address)?;
        let token_file = PathBuf::from(opt.get("--token-file")?);
        let credential = secret();
        write_new(&token_file, credential.as_bytes())?;
        let result = management::action(
            &invite.address,
            &invite.code,
            invite.instance_id,
            json!({"type":"redeemInvite","credential":credential}),
            Duration::from_secs(10),
        )?;
        if result["deviceId"].is_string() {
            SavedRemote {
                address: invite.address,
                instance_id: Some(invite.instance_id),
                store_id: None,
                token_file: Some(token_file),
            }
            .save(name, &credential)?;
        }
        return Ok(result);
    }
    let profile = SavedRemote::load(name)?;
    let mut remote = Remote {
        instance: profile.instance_id.context(ProbeError::NotManaged)?,
        token: profile.secret(name)?,
        profile,
    };
    Ok(match command {
        "update" => return remote.update(name, &opt, output_json),
        "update-status" => {
            opt.only(&["--operation-id", "--request-id"])?;
            ensure!(opt.0.len() <= 1, "use only one update identifier");
            remote.call(json!({"type":"getUpdate","operationId":opt.id("--operation-id")?,"requestId":opt.id("--request-id")?}))?
        }
        "update-cancel" => {
            opt.only(&["--operation-id", "--request-id"])?;
            remote.call(json!({"type":"cancelUpdate","operationId":opt.id("--operation-id")?.context("--operation-id required")?,
                "requestId":opt.id("--request-id")?.unwrap_or_else(Uuid::new_v4)}))?
        }
        "pair-code" => {
            opt.only(&["--out"])?;
            let invite = Invitation {
                address: remote.profile.address.clone(),
                instance_id: remote.instance,
                code: secret(),
            };
            let file = Path::new(opt.get("--out")?);
            write_new(file, &serde_json::to_vec(&invite)?)?;
            remote.call(json!({"type":"createInvite","code":invite.code}))?
        }
        "devices" => {
            opt.only(&[])?;
            remote.call(json!({"type":"listDevices"}))?
        }
        "revoke" => {
            opt.only(&["--device-id", "--yes"])?;
            ensure!(opt.has("--yes"), "revoke requires --yes");
            remote.call(json!({"type":"revokeDevice","deviceId":opt.id("--device-id")?.context("--device-id required")?}))?
        }
        "rotate" => {
            opt.only(&["--out", "--yes"])?;
            ensure!(opt.has("--yes"), "rotate requires --yes");
            let file = PathBuf::from(opt.get("--out")?);
            let credential = secret();
            write_new(&file, credential.as_bytes())?;
            let result = remote.call(json!({"type":"rotateToken","credential":credential}))?;
            if result["rotated"] == true {
                remote.profile.token_file = Some(file);
                remote.profile.save(name, &credential)?;
            }
            result
        }
        _ => bail!("unsupported remote command (use --help)"),
    })
}

fn exit_status(command: &str, value: &Value) -> u8 {
    match value["error"]["code"].as_str() {
        Some("unauthorized") => 4,
        Some(
            "busy" | "tooLate" | "stalePlan" | "updateConflict" | "targetChanged" | "deviceLimit",
        ) => 5,
        Some("unsupported" | "incompatible" | "notManaged") => 6,
        Some("verificationFailed" | "rolledBack") => 7,
        Some("needsRecovery") => 8,
        Some("invalidRequest") => 2,
        Some(_) => 3,
        None if command == "update" => match value["state"].as_str() {
            Some("failed" | "rolledBack") => 7,
            Some("needsRecovery") => 8,
            _ => 0,
        },
        None => 0,
    }
}

pub fn run(args: &[String], output_json: bool) -> Result<ExitCode> {
    let [command, name, flags @ ..] = args else {
        bail!("expected a remote command and saved name")
    };
    let value = run_command(command, name, Options::parse(flags)?, output_json)?;
    let code = exit_status(command, &value);
    if output_json {
        println!("{value}");
    } else {
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(ExitCode::from(code))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn errors_are_distinct_from_observed_terminal_states() {
        let result = json!({"state":"rolledBack","error":"unhealthy"});
        assert_eq!(exit_status("update", &result), 7);
        assert_eq!(exit_status("update-status", &result), 0);
        assert_eq!(
            exit_status("update", &json!({"error":{"code":"stalePlan"}})),
            5
        );
        assert_eq!(exit_status("update", &json!({"state":"waitingForIdle"})), 0);
    }
    #[test]
    fn no_duplicate_flags_missing_values_or_nil_identifiers() {
        assert!(Options::parse(&["--yes".into(), "--yes".into()]).is_err());
        assert!(Options::parse(&["--to".into(), "--yes".into()]).is_err());
        assert!(
            Options::parse(&["--request-id".into(), Uuid::nil().to_string()])
                .unwrap()
                .id("--request-id")
                .is_err()
        );
    }
}
