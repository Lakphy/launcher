//! Headless CLI. The desktop still starts the worker binary directly.
mod doctor;
mod host;
mod remote;
mod service;

use anyhow::{Context, Result, bail};
use launcher_client::{PROTOCOL_VERSION, ProbeError};
use serde_json::json;
use std::{
    env,
    process::{Command, ExitCode},
};

const VERSION: &str = env!("LAUNCHER_RELEASE_VERSION");
const BUILD_ID: &str = env!("LAUNCHER_BUILD_ID");
const HELP: &str = "Launcher daemon

  launcher-daemon --version [--json]
  launcher-daemon run --data-dir ABSOLUTE_PATH [--bind 127.0.0.1:0] [--no-background-quota]
  launcher-daemon init --instance NAME [--remote --bind IP:PORT --tls-cert PATH --tls-key PATH] [--web-password-file PATH]
  launcher-daemon service run|install|start|stop|uninstall|repair --instance NAME
  launcher-daemon doctor --instance NAME [--json]
  launcher-daemon remote add NAME --address wss://HOST:PORT [--token-file PATH] [--json]
  launcher-daemon remote version NAME|ADDRESS [--token-file PATH] [--json]
  launcher-daemon remote update NAME --check [--to VERSION]
  launcher-daemon remote update NAME --to VERSION [--when-idle] [--yes --request-id UUID] [--wait|--no-wait]
  launcher-daemon remote update-status NAME [--request-id UUID|--operation-id UUID]
  launcher-daemon remote update-cancel NAME --operation-id UUID [--request-id UUID]
  launcher-daemon remote pair-code NAME --out ABSOLUTE_INVITE_FILE
  launcher-daemon remote pair NEW_NAME --invite-file PATH --token-file ABSOLUTE_NEW_FILE
  launcher-daemon remote review NAME [--session-id UUID]
  launcher-daemon remote resolve NAME --session-id UUID --operation-id UUID --revision NUMBER --yes
  launcher-daemon remote devices NAME
  launcher-daemon remote revoke NAME --device-id UUID --yes
  launcher-daemon remote rotate NAME --out ABSOLUTE_NEW_TOKEN_FILE --yes

All remote commands support --json. Updates require a saved instance.

Use LAUNCHER_DAEMON_TOKEN for the server or a one-time query. Named remotes
use macOS Keychain or an explicit owner-only token file. Plain ws:// is
limited to loopback. See 'run --help' for standalone worker options.";

fn worker(args: &[String]) -> Result<ExitCode> {
    // The legacy desktop binary intentionally defaults to the desktop store.
    // The npm entry point never falls back to that database.
    let informational = match args {
        [flag] => matches!(flag.as_str(), "--help" | "-h" | "--version" | "-V"),
        [flag, json] => matches!(flag.as_str(), "--version" | "-V") && json == "--json",
        _ => false,
    };
    if !informational {
        if !args
            .windows(2)
            .any(|pair| pair[0] == "--data-dir" && std::path::Path::new(&pair[1]).is_absolute())
        {
            bail!("run requires --data-dir ABSOLUTE_PATH for a separate instance");
        }
        if args.iter().any(|arg| arg == "--allow-non-loopback") {
            bail!("use init --remote and a TLS certificate for remote access");
        }
    }
    let cli = env::current_exe()?;
    // Never search PATH or recurse into the npm entry point.
    let sibling = if cli.file_stem().is_some_and(|s| s == "launcher-daemon-cli") {
        "launcher-daemon"
    } else {
        "launcher-worker"
    };
    let mut cmd = Command::new(cli.with_file_name(format!("{sibling}{}", env::consts::EXE_SUFFIX)));
    cmd.args(args).env_remove("LAUNCHER_NPM_PACKAGE_VERSION");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(cmd.exec()).context("could not start bundled launcher-worker")
    }
    #[cfg(not(unix))]
    Ok(ExitCode::from(cmd.status()?.code().unwrap_or(1) as u8))
}

fn run(mut args: Vec<String>, json_output: bool) -> Result<ExitCode> {
    if let Some(outcome) = host::dispatch(&mut args, json_output)? {
        return Ok(outcome);
    }
    let mut result = json!({
        "schema": 1, "cliVersion": VERSION, "buildId": BUILD_ID,
        "npmPackageVersion": env::var("LAUNCHER_NPM_PACKAGE_VERSION").ok(),
        "protocolVersion": PROTOCOL_VERSION
    });
    let display = match args.first().map(String::as_str) {
        None | Some("--help" | "-h") if args.len() <= 1 && !json_output => HELP.to_owned(),
        Some("--version" | "-V") if args.len() == 1 => {
            format!("launcher-daemon {VERSION} ({BUILD_ID})")
        }
        Some("remote") if !matches!(args.get(1).map(String::as_str), Some("add" | "version")) => {
            return remote::operations::run(&args[1..], json_output);
        }
        Some("remote") => {
            let info = remote::query(&args[1..])?;
            let display = match (&info.running_version, &info.daemon_version) {
                (Some(version), _) => format!(
                    "daemon {version} (protocol {})",
                    info.protocol_version.unwrap_or_default()
                ),
                (None, Some(legacy)) => {
                    format!("daemon release unknown (legacy self-report {legacy})")
                }
                (None, None) => "daemon unavailable".to_owned(),
            };
            let display = if let Some(manager) = &info.manager_version {
                format!(
                    "{display}, manager {manager}, server CLI {}",
                    info.server_cli_version.as_deref().unwrap_or("unknown")
                )
            } else {
                display
            };
            let npm = result["npmPackageVersion"].take();
            result = serde_json::to_value(info)?;
            result["schema"] = json!(1);
            result["cliVersion"] = json!(VERSION);
            result["cliBuildId"] = json!(BUILD_ID);
            result["npmPackageVersion"] = npm;
            if args.get(1).is_some_and(|s| s == "add") {
                result["remote"] = json!(args[2]);
                format!("Saved {}. {display}", args[2])
            } else {
                display
            }
        }
        _ => bail!("invalid arguments (use --help)"),
    };
    if json_output {
        println!("{result}");
    } else {
        println!("{display}");
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1).collect::<Vec<_>>();
    let json_output = args.iter().any(|arg| arg == "--json");
    let outcome = match args.first().map(String::as_str) {
        Some("run") => worker(&args[1..]),
        Some(
            "--bind"
            | "--allow-origin"
            | "--allow-non-loopback"
            | "--parent-pid"
            | "--data-dir"
            | "--no-background-quota",
        ) => worker(&args),
        _ => {
            args.retain(|arg| arg != "--json");
            run(args, json_output)
        }
    };
    match outcome {
        Ok(code) => code,
        Err(error) => {
            let (status, code) = match error.downcast_ref::<ProbeError>() {
                Some(ProbeError::InvalidAddress) => (2, "invalidAddress"),
                Some(ProbeError::Authentication) => (4, "authenticationFailed"),
                Some(ProbeError::InstanceMismatch) => (6, "instanceMismatch"),
                Some(ProbeError::StoreMismatch) => (6, "storeMismatch"),
                Some(ProbeError::NotManaged) => (6, "notManaged"),
                Some(ProbeError::Protocol) => (6, "incompatibleProtocol"),
                Some(ProbeError::Timeout) => (3, "timeout"),
                Some(_) => (3, "connectionFailed"),
                None => (2, "configuration"),
            };
            if json_output {
                println!(
                    "{}",
                    json!({"schema":1, "error":{"code":code, "message":error.to_string()}})
                );
            } else {
                eprintln!("launcher-daemon: {error}");
            }
            ExitCode::from(status)
        }
    }
}
