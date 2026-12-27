//! Host installation never modifies an npm prefix. The fixed bootstrap and
//! release directory remain usable after Node or the original package moves.
use anyhow::{Context, Result, bail, ensure};
use launcher_manager::{BUILD, Config, PROGRAMS, Selection, VERSION, digest, valid_id};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File},
    io::Write,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};
use uuid::Uuid;

fn base() -> Result<PathBuf> {
    let data = dirs::data_local_dir()
        .filter(|p| p.is_absolute())
        .context("missing application data directory")?;
    Ok(data.join("Launcher/instances"))
}

fn instance(name: &str) -> Result<PathBuf> {
    ensure!(
        valid_id(name) && name.len() <= 64 && !name.contains(['.', '+']),
        "invalid instance name"
    );
    let root = base()?.join(name);
    ensure!(!root.is_symlink(), "invalid instance directory");
    Ok(root)
}

enum SelectedInstance {
    None,
    Single(String),
    Multiple,
}

fn selected() -> Result<SelectedInstance> {
    let mut found = None;
    let dir = base()?;
    if !dir.try_exists()? {
        return Ok(SelectedInstance::None);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let kind = entry.file_type()?;
        ensure!(!kind.is_symlink(), "invalid instance directory");
        if !kind.is_dir() {
            continue;
        }
        if found.is_some() {
            return Ok(SelectedInstance::Multiple);
        }
        found = Some(name);
    }
    Ok(found.map_or(SelectedInstance::None, SelectedInstance::Single))
}

fn private(path: &Path, data: &[u8]) -> Result<()> {
    let mut options = File::options();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(data)?;
    file.sync_all()?;
    Ok(())
}

fn install(release: &Path, stage: &Path) -> Result<()> {
    ensure!(valid_id(BUILD), "invalid build id");
    let cli = env::current_exe()?;
    let development = cli.file_stem().is_some_and(|n| n == "launcher-daemon-cli");
    let sources = [
        cli.clone(),
        cli.with_file_name(if development {
            "launcher-daemon"
        } else {
            "launcher-worker"
        }),
        cli.with_file_name("launcher-manager"),
    ];
    fs::create_dir_all(release)?;
    let mut hashes = Vec::new();
    for (index, name) in PROGRAMS.into_iter().enumerate() {
        let binary = release.join(name);
        fs::copy(&sources[index], &binary).with_context(|| format!("missing bundled {name}"))?;
        File::open(&binary)?.sync_all()?;
        if index != 0 {
            let version = Command::new(&binary)
                .args(["--version", "--json"])
                .env_remove(launcher_client::DAEMON_TOKEN_ENV)
                .output()?;
            let report: Value = serde_json::from_slice(&version.stdout)?;
            let key = if index == 1 {
                "releaseVersion"
            } else {
                "managerVersion"
            };
            ensure!(
                version.status.success() && report[key] == VERSION && report["buildId"] == BUILD,
                "inconsistent bundled {name}"
            );
        }
        hashes.push(digest(&binary)?);
    }
    let current = Selection {
        schema: 1,
        build_id: BUILD.into(),
        version: VERSION.into(),
        sha256: hashes.try_into().expect("three programs"),
    };
    private(&stage.join("current.json"), &serde_json::to_vec(&current)?)?;
    fs::copy(&cli, stage.join("launcher-bootstrap"))?;
    File::open(stage.join("launcher-bootstrap"))?.sync_all()?;
    Ok(())
}

fn initialize(name: &str, root: &Path, args: &[String]) -> Result<Value> {
    let (mut bind, mut tls_cert, mut tls_key) = (None, None, None);
    let mut remote = false;
    let mut web_verifier = None;
    let mut origins = Vec::new();
    let mut background_quota = true;
    let mut options = args.iter().map(String::as_str);
    while let Some(flag) = options.next() {
        match flag {
            "--remote" => remote = true,
            "--web-password-file" if web_verifier.is_none() => {
                let path = Path::new(options.next().context("missing Web password file")?);
                ensure!(
                    path.is_absolute(),
                    "--web-password-file requires an absolute path"
                );
                let secret = String::from_utf8(launcher_manager::read_private(path)?)
                    .context("invalid Web password encoding")?;
                let secret = secret.trim_end_matches(['\r', '\n']);
                ensure!(
                    secret.len() >= 12 && !secret.contains(['\r', '\n', '\0']),
                    "Web password must be one line of at least 12 bytes"
                );
                web_verifier = Some(launcher_client::web_password::WebPassword::from_password(
                    secret,
                ));
            }
            "--bind" if bind.is_none() => {
                bind = Some(options.next().context("missing bind address")?.parse()?)
            }
            "--tls-cert" if tls_cert.is_none() => {
                tls_cert = Some(PathBuf::from(
                    options.next().context("missing certificate")?,
                ))
            }
            "--tls-key" if tls_key.is_none() => {
                tls_key = Some(PathBuf::from(options.next().context("missing TLS key")?))
            }
            "--no-background-quota" => background_quota = false,
            "--allow-origin" => origins.extend(launcher_client::parse_allowed_origins(
                options.next().context("missing origin")?,
            )?),
            _ => bail!("invalid init option (use --help)"),
        }
    }
    ensure!(
        !remote || bind.is_some(),
        "--remote requires --bind IP:PORT"
    );
    let bind: std::net::SocketAddr = bind.unwrap_or("127.0.0.1:34123".parse()?);
    ensure!(
        bind.ip().is_loopback() || remote,
        "non-loopback exposure requires --remote"
    );
    ensure!(
        !remote || tls_cert.is_some() && tls_key.is_some(),
        "--remote requires --tls-cert PATH and --tls-key PATH"
    );
    let config = Config {
        schema: 1,
        instance_id: Uuid::new_v4(),
        bind,
        tls_cert,
        tls_key,
        allowed_origins: origins,
        background_quota,
    };
    config.tls()?;
    ensure!(
        !root.try_exists()?,
        "instance already exists, credentials unchanged"
    );
    let _listener = TcpListener::bind(bind).context("service address is unavailable")?;
    let base = base()?;
    let mut mkdir = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        mkdir.mode(0o700);
    }
    mkdir.recursive(true).create(&base)?;
    let stage = base.join(format!(".init-{}", config.instance_id));
    mkdir.recursive(false).create(&stage)?;
    let result = (|| -> Result<()> {
        for dir in ["data", "logs", "updates", "staging"] {
            mkdir.create(stage.join(dir))?;
        }
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        private(&stage.join("token"), token.as_bytes())?;
        if let Some(verifier) = web_verifier {
            private(
                &stage.join("web-verifier.json"),
                &serde_json::to_vec(&verifier)?,
            )?;
        }
        private(
            &stage.join("host.json"),
            &serde_json::to_vec_pretty(&config)?,
        )?;
        let release = stage.join("releases").join(BUILD);
        install(&release, &stage)?;
        Selection::current(&stage)?;
        // Only init may create an instance database. A missing volume on a
        // later restart must leave the host in management-only mode.
        let init = Command::new(release.join("launcher-worker"))
            .arg("--initialize-database")
            .arg(stage.join("data"))
            .env_remove(launcher_client::DAEMON_TOKEN_ENV)
            .status()?;
        ensure!(init.success(), "could not initialize instance storage");
        fs::rename(&stage, root)?;
        #[cfg(unix)]
        File::open(&base)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    result?;
    Ok(
        json!({"schema":1,"instance":name,"instanceId":config.instance_id,"root":root,
        "tokenFile":root.join("token"),"address":bind,"tls":config.tls_cert.is_some()}),
    )
}

fn exec(path: &Path, args: &[String], remote: bool) -> Result<ExitCode> {
    let mut command = Command::new(path);
    command.args(args);
    // Only a one-time remote query may consume the calling shell's token.
    if !remote {
        command.env_remove(launcher_client::DAEMON_TOKEN_ENV);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec()).context("could not launch the installed program")
    }
    #[cfg(not(unix))]
    Ok(ExitCode::from(command.status()?.code().unwrap_or(1) as u8))
}

pub(super) fn dispatch(raw: &mut Vec<String>, json_output: bool) -> Result<Option<ExitCode>> {
    let mut args = raw.to_vec();
    let explicit = if let Some(i) = args.iter().position(|a| a == "--instance") {
        args.remove(i);
        ensure!(i < args.len(), "missing instance name");
        Some(args.remove(i))
    } else {
        None
    };
    let version = matches!(args.first().map(String::as_str), Some("--version" | "-V"));
    let remote = args.first().is_some_and(|a| a == "remote");
    if !version
        && !remote
        && !matches!(
            args.first().map(String::as_str),
            Some("init" | "service" | "doctor")
        )
    {
        ensure!(explicit.is_none(), "--instance applies to host commands");
        return Ok(None);
    }
    let name = match explicit {
        Some(name) => name,
        None if version || remote => match selected()? {
            SelectedInstance::Single(name) => name,
            // Multiple local instances must not break host-independent
            // `remote` or `--version` commands when `--instance` is omitted.
            SelectedInstance::None | SelectedInstance::Multiple => return Ok(None),
        },
        None => bail!("specify --instance NAME"),
    };
    let root = instance(&name)?;
    let result = if args[0] == "init" {
        initialize(&name, &root, &args[1..])?
    } else {
        ensure!(root.is_dir(), "unknown instance");
        if args.as_slice() == ["service", "repair"] {
            launcher_manager::updates::repair(&root)?
        } else if args[0] == "service"
            && args.len() == 2
            && matches!(args[1].as_str(), "stop" | "uninstall")
        {
            // Even a corrupt release must not prevent stopping a service.
            super::service::control(&args[1], &name, &root)?
        } else {
            if args.as_slice() == ["service", "run"] {
                launcher_manager::updates::bootstrap(&root)?;
            }
            let (selection, release) = Selection::current(&root)?;
            let cli = release.join("launcher-daemon");
            if args.as_slice() != ["service", "run"] {
                ensure!(!version || args.len() == 1, "invalid version options");
                if env::current_exe()?.canonicalize()? != cli.canonicalize()? {
                    let mut forwarded = raw.clone();
                    if json_output {
                        forwarded.push("--json".into());
                    }
                    return exec(&cli, &forwarded, remote).map(Some);
                }
                ensure!(
                    selection.build_id == BUILD && selection.version == VERSION,
                    "selected CLI mismatch"
                );
                if remote || version {
                    *raw = args;
                    return Ok(None);
                }
            }
            let config = Config::load(&root)?;
            // The manager validates TLS before binding. Let it record a
            // candidate startup failure in the recovery journal if needed.
            if args.as_slice() != ["service", "run"] {
                config.tls()?;
            }
            match args.as_slice() {
                [cmd] if cmd == "doctor" => {
                    super::doctor::report(&name, &root, &config, &selection)
                }
                [cmd, action] if cmd == "service" && action == "run" => {
                    let manager = release.join("launcher-manager");
                    let flags = [
                        "--instance-root".into(),
                        root.to_str().context("non UTF-8 root")?.into(),
                    ];
                    let result = exec(&manager, &flags, false);
                    // An exec failure happened before the candidate could
                    // report health. Re-enter the same recovery decision as
                    // after power loss, once only and never after commitment.
                    if result.is_err() && launcher_manager::updates::verifying(&root) {
                        launcher_manager::updates::bootstrap(&root)?;
                        let (_, fallback) = Selection::current(&root)?;
                        if fallback != release {
                            return exec(&fallback.join("launcher-manager"), &flags, false)
                                .map(Some);
                        }
                    }
                    return result.map(Some);
                }
                [cmd, action]
                    if cmd == "service" && matches!(action.as_str(), "install" | "start") =>
                {
                    super::service::control(action, &name, &root)?
                }
                _ => bail!("invalid host command (use --help)"),
            }
        }
    };
    if json_output {
        println!("{result}");
    } else {
        println!("{}", serde_json::to_string_pretty(&result)?);
    }
    Ok(Some(ExitCode::SUCCESS))
}
