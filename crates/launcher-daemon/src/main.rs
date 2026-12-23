use std::io::Write as _;
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use launcher_protocol::{
    DAEMON_TOKEN_ENV, DaemonIdentity, DaemonReady, InstallationKind, PROTOCOL_VERSION,
};

const VERSION: &str = env!("LAUNCHER_RELEASE_VERSION");
const BUILD_ID: &str = env!("LAUNCHER_BUILD_ID");

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().is_some_and(|s| s == "run") {
        args.next();
    }
    // Called once by init, before the staging directory is published. Normal
    // managed startup has no create permission in the SQLite open flags.
    if args.peek().is_some_and(|s| s == "--initialize-database") {
        args.next();
        let data = PathBuf::from(args.next().context("missing instance data directory")?);
        if args.next().is_some() || !data.is_absolute() || !data.symlink_metadata()?.is_dir() {
            bail!("invalid instance data directory");
        }
        let db = data.join("app.db");
        std::fs::File::create_new(&db)?;
        launcher_core::persistence::StateStore::managed(db).load()?;
        return Ok(());
    }
    let arguments = Arguments::parse(args)?;
    if arguments.version {
        if arguments.json {
            println!(
                "{}",
                serde_json::json!({
                    "schema": 1, "releaseVersion": VERSION, "buildId": BUILD_ID,
                    "protocolVersion": PROTOCOL_VERSION
                })
            );
        } else {
            println!("launcher-daemon {VERSION} ({BUILD_ID})");
        }
        return Ok(());
    }
    let token = std::env::var(DAEMON_TOKEN_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty());
    let verifier = launcher_protocol::web_password::WEB_PASSWORD_ENV;
    let password = std::env::var_os(verifier);
    let desktop_control = std::env::var(launcher_protocol::DESKTOP_CONTROL_ENV)
        .ok()
        .and_then(|s| uuid::Uuid::parse_str(&s).ok())
        .filter(|key| !key.is_nil());
    let host_key = launcher_protocol::computer_use::HOST_KEY_ENV;
    let computer_host = std::env::var(host_key)
        .ok()
        .and_then(|s| uuid::Uuid::parse_str(&s).ok())
        .filter(|key| cfg!(debug_assertions) && !key.is_nil());
    // SAFETY: still single-threaded. Strip secrets before diagnostics starts
    // its writer, and before any provider or workspace process can inherit them.
    unsafe {
        std::env::remove_var(DAEMON_TOKEN_ENV);
        std::env::remove_var(verifier);
        std::env::remove_var(host_key);
        std::env::remove_var(launcher_protocol::DESKTOP_CONTROL_ENV);
    }
    launcher_diagnostics::start_in(
        "daemon",
        VERSION,
        arguments.data_dir.as_ref().map(|d| d.join("logs")),
    );
    let started = std::time::Instant::now();
    let mut stage = "credentials";
    let outcome = token
        .context("launcher-daemon authentication token is missing")
        .and_then(|token| {
            run(
                arguments,
                token,
                password,
                computer_host,
                desktop_control,
                &mut stage,
            )
        });
    if let Err(error) = &outcome {
        let mut event = launcher_diagnostics::Event::new("daemon.failed");
        event.operation = Some(stage);
        event.elapsed_ms = Some(started.elapsed().as_millis() as u64);
        if stage == "credentials" {
            event.cause = Some("credentials_missing");
        }
        event.classify_error_only(error.root_cause());
        event.error();
    }
    launcher_diagnostics::finish();
    outcome
}

fn run(
    arguments: Arguments,
    token: String,
    password: Option<std::ffi::OsString>,
    computer_host: Option<uuid::Uuid>,
    desktop_control: Option<uuid::Uuid>,
    stage: &mut &'static str,
) -> anyhow::Result<()> {
    *stage = "web_ui";
    let web_ui = match password {
        Some(value) => {
            let password =
                serde_json::from_str(value.to_str().context("invalid Web UI verifier")?)?;
            let app = std::env::var_os(launcher_protocol::APP_EXECUTABLE_ENV)
                .context("Web UI requires bundled application resources")?;
            let directory = std::path::Path::new(&app)
                .parent()
                .context("invalid app path")?;
            let assets = if cfg!(target_os = "macos") {
                directory.join("../Resources/web-ui")
            } else if cfg!(target_os = "linux") && !cfg!(debug_assertions) {
                directory.join("../share/launcher/web-ui")
            } else {
                directory.join("resources/web-ui")
            };
            Some(Arc::new(launcher_core::WebUi::new(assets, password)?))
        }
        None => None,
    };
    *stage = "bind";
    let listener = TcpListener::bind(&arguments.bind)
        .with_context(|| format!("could not bind launcher-daemon to {}", arguments.bind))?;
    let address = listener.local_addr()?;
    ensure_bind_allowed(address, arguments.allow_non_loopback)?;
    *stage = "lifecycle";
    let shutdown = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    for signal in [libc::SIGTERM, libc::SIGINT] {
        signal_hook::flag::register(signal, shutdown.clone())?;
    }
    let ready = DaemonReady {
        address: address.to_string(),
        protocol_version: PROTOCOL_VERSION,
        pid: std::process::id(),
    };
    let announce = || -> anyhow::Result<()> {
        println!("{}", serde_json::to_string(&ready)?);
        std::io::stdout().flush()?;
        Ok(())
    };
    if !arguments.managed {
        announce()?;
    }

    if let Some(parent_pid) = arguments.parent_pid {
        let monitor_shutdown = shutdown.clone();
        std::thread::Builder::new()
            .name("launcher-daemon-parent".into())
            .spawn(move || {
                while !monitor_shutdown.load(Ordering::Acquire) {
                    if !process_is_alive(parent_pid) {
                        launcher_diagnostics::Event::new("daemon.parent_exited").emit();
                        monitor_shutdown.store(true, Ordering::Release);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            })?;
    }

    *stage = "settings";
    let (task_path, settings_path) = if let Some(data) = &arguments.data_dir {
        launcher_core::projectless::set_workspace_root(Some(data.join("projects")));
        launcher_core::model_catalog::set_cache_directory(data.join("model-cache"))?;
        (data.join("app.db"), data.join("settings.json"))
    } else {
        (
            launcher_core::persistence::StateStore::default_path(),
            launcher_core::DaemonSettings::default_path(),
        )
    };
    // A desktop language preference must never configure a shared service.
    let client_settings_path = task_path.with_file_name("settings.json");
    let settings =
        launcher_core::DaemonSettingsStore::open_with_legacy(settings_path, [client_settings_path])
            .context("could not load daemon settings")?;
    let instance_id = if arguments.managed {
        let root = arguments
            .data_dir
            .as_deref()
            .and_then(|p| p.parent())
            .context("missing managed instance directory")?;
        Some(launcher_manager::Config::load(root)?.instance_id)
    } else {
        None
    };
    let task_store = if arguments.managed {
        launcher_core::persistence::StateStore::managed_existing(task_path)
    } else {
        launcher_core::persistence::StateStore::daemon(task_path)
    };
    *stage = "backend";
    let backend = Arc::new(
        launcher_core::daemon::LauncherBackend::new(settings, task_store)?
            .with_computer_host(computer_host),
    );
    if arguments.managed {
        // Let the manager budget a slow database open or schema migration
        // separately from the short, authenticated network probe.
        announce()?;
    }
    *stage = "serve";
    launcher_core::serve(
        listener,
        token,
        backend,
        shutdown,
        launcher_core::ServerOptions {
            identity: Some(DaemonIdentity {
                instance_id,
                release_version: VERSION.into(),
                build_id: Some(BUILD_ID.into()),
                installation_kind: if arguments.managed {
                    InstallationKind::Managed
                } else if arguments.parent_pid.is_some()
                    && std::env::var_os(launcher_protocol::APP_EXECUTABLE_ENV).is_some()
                {
                    InstallationKind::DesktopBundled
                } else {
                    InstallationKind::Standalone
                },
            }),
            allowed_origins: arguments.allowed_origins.into_iter().collect(),
            allow_shutdown: false,
            desktop_control: desktop_control
                .filter(|_| !arguments.managed && arguments.parent_pid.is_some()),
            enable_background_quota: !arguments.no_background_quota,
            web_ui,
        },
    )
}

fn ensure_bind_allowed(address: SocketAddr, allow_non_loopback: bool) -> anyhow::Result<()> {
    if address.ip().is_loopback() || allow_non_loopback {
        return Ok(());
    }
    bail!(
        "refusing non-loopback daemon bind {address}; pass --allow-non-loopback only after configuring authentication and exact browser origins"
    )
}

#[derive(Default)]
struct Arguments {
    managed: bool,
    data_dir: Option<PathBuf>,
    no_background_quota: bool,
    version: bool,
    json: bool,
    bind: String,
    parent_pid: Option<u32>,
    allowed_origins: Vec<String>,
    allow_non_loopback: bool,
}

impl Arguments {
    fn parse(arguments: impl IntoIterator<Item = String>) -> anyhow::Result<Self> {
        let mut parsed = Self {
            bind: "127.0.0.1:0".to_owned(),
            ..Self::default()
        };
        let mut arguments = arguments.into_iter();
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--version" | "-V" => parsed.version = true,
                "--json" => parsed.json = true,
                "--managed" => parsed.managed = true,
                "--no-background-quota" => parsed.no_background_quota = true,
                "--data-dir" => {
                    let path = arguments
                        .next()
                        .map(PathBuf::from)
                        .filter(|p| p.is_absolute())
                        .context("--data-dir requires an absolute path")?;
                    if parsed.data_dir.replace(path).is_some() {
                        bail!("duplicate --data-dir");
                    }
                }
                "--bind" => {
                    parsed.bind = arguments
                        .next()
                        .ok_or_else(|| anyhow!("--bind requires an address"))?;
                }
                "--parent-pid" => {
                    parsed.parent_pid = Some(
                        arguments
                            .next()
                            .ok_or_else(|| anyhow!("--parent-pid requires a process id"))?
                            .parse()
                            .context("--parent-pid is not a valid process id")?,
                    );
                }
                "--allow-origin" => {
                    let origin = arguments
                        .next()
                        .filter(|origin| !origin.trim().is_empty())
                        .ok_or_else(|| anyhow!("--allow-origin requires an origin"))?;
                    parsed.allowed_origins.push(origin);
                }
                "--allow-non-loopback" => {
                    parsed.allow_non_loopback = true;
                }
                "--help" | "-h" => {
                    println!(
                        "usage: {} [--version [--json]] | [run] [--bind ADDRESS] [--data-dir ABSOLUTE_PATH] [--no-background-quota] [--allow-non-loopback] [--parent-pid PID] [--allow-origin ORIGIN]...",
                        env!("CARGO_BIN_NAME")
                    );
                    std::process::exit(0);
                }
                unknown => bail!("unknown argument {unknown:?}"),
            }
        }
        if parsed.managed
            && (parsed.data_dir.is_none()
                || parsed.parent_pid.is_none()
                || parsed.allow_non_loopback)
        {
            bail!("managed workers require a private directory, supervisor and loopback listener");
        }
        if parsed.json && !parsed.version {
            bail!("--json requires --version");
        }
        Ok(parsed)
    }
}

#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    let result = unsafe { libc::kill(pid as i32, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Windows reuses process ids, so the handle is opened for the narrowest
/// right that answers the question and closed immediately. A pid that no
/// longer exists fails to open; one that has exited but is still held open by
/// another handle reports an exit code instead of `STILL_ACTIVE`.
#[cfg(windows)]
fn process_is_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut exit_code = 0_u32;
        let read = GetExitCodeProcess(handle, &mut exit_code);
        CloseHandle(handle);
        // A failed read leaves the parent's state unknown; outliving the app
        // is the safer error than shutting a live daemon down.
        read == 0 || exit_code == STILL_ACTIVE as u32
    }
}

#[cfg(not(any(unix, windows)))]
fn process_is_alive(_pid: u32) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_loopback_listener_requires_an_explicit_flag() {
        assert!(ensure_bind_allowed("127.0.0.1:3000".parse().unwrap(), false).is_ok());
        assert!(ensure_bind_allowed("[::1]:3000".parse().unwrap(), false).is_ok());
        assert!(ensure_bind_allowed("0.0.0.0:3000".parse().unwrap(), false).is_err());
        assert!(ensure_bind_allowed("[::]:3000".parse().unwrap(), false).is_err());
        assert!(ensure_bind_allowed("0.0.0.0:3000".parse().unwrap(), true).is_ok());
    }

    #[test]
    fn parses_repeated_browser_origin_allowlist_entries() {
        let arguments = Arguments::parse([
            "--allow-origin".into(),
            "https://app.launcher.test".into(),
            "--allow-origin".into(),
            "http://localhost:3000".into(),
        ])
        .unwrap();

        assert_eq!(
            arguments.allowed_origins,
            ["https://app.launcher.test", "http://localhost:3000"]
        );
        assert!(!arguments.allow_non_loopback);
    }

    #[test]
    fn parses_explicit_non_loopback_opt_in() {
        let arguments = Arguments::parse(["--allow-non-loopback".into()]).unwrap();
        assert!(arguments.allow_non_loopback);
    }
}
