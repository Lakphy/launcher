use anyhow::{Context, Result, ensure};
use launcher_client::{
    DAEMON_TOKEN_ENV, DaemonClient, DaemonInfo, DaemonReady, InstallationKind, PROTOCOL_VERSION,
};
use launcher_diagnostics::Event;
use launcher_manager::{BUILD, VERSION};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, Command},
    sync::{oneshot, watch},
    time::{Instant, sleep, timeout},
};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq)]
pub enum Stop {
    Running,
    Shutdown,
    Upgrade,
}

const STARTUP_TIMEOUT: Duration = Duration::from_secs(90);
const STOP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub struct Endpoint {
    pub address: SocketAddr,
    pub token: String,
    instance: Uuid,
    epoch: Option<Uuid>,
}

impl Endpoint {
    pub async fn control(&self, maintenance: &str) -> Result<Vec<String>> {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{client_async, tungstenite::Message};
        timeout(Duration::from_secs(5), async {
            let tcp = tokio::net::TcpStream::connect(self.address).await?;
            tcp.set_nodelay(true)?;
            let (mut socket, _) = client_async(format!("ws://{}/v1", self.address), tcp).await?;
            let control = serde_json::json!({"maintenance":maintenance,"token":self.token});
            socket.send(Message::text(control.to_string())).await?;
            let response = socket
                .next()
                .await
                .context("worker maintenance unavailable")??;
            let blockers = serde_json::from_str(response.to_text()?)?;
            Ok(blockers)
        })
        .await?
    }

    pub async fn probe(self) -> Result<DaemonInfo> {
        let info = tokio::task::spawn_blocking(move || {
            DaemonClient::probe(
                &self.address.to_string(),
                &self.token,
                Duration::from_secs(3),
            )
        })
        .await??;
        ensure!(
            info.installation_kind == Some(InstallationKind::Managed)
                && info.instance_id == Some(self.instance)
                && info.protocol_version == PROTOCOL_VERSION
                && info.release_version.as_deref() == Some(VERSION)
                && info.build_id.as_deref() == Some(BUILD)
                && info.epoch.is_some_and(|id| !id.is_nil())
                && self
                    .epoch
                    .is_none_or(|expected| info.epoch == Some(expected)),
            "worker reported unexpected identity"
        );
        Ok(info)
    }
}

async fn launch(
    root: &Path,
    release: &Path,
    instance: Uuid,
    gateway_port: u16,
    quota: bool,
    stop: &mut watch::Receiver<Stop>,
) -> Result<(Child, Endpoint)> {
    ensure!(
        root.join("data").symlink_metadata()?.is_dir(),
        "instance data directory unavailable"
    );
    let token = Uuid::new_v4().simple().to_string();
    let mut command = Command::new(release.join("launcher-worker"));
    command
        .args(["--managed", "--bind", "127.0.0.1:0", "--data-dir"])
        .arg(root.join("data"))
        .arg("--parent-pid")
        .arg(std::process::id().to_string())
        .env_remove(launcher_client::APP_EXECUTABLE_ENV)
        .env_remove(launcher_client::web_password::WEB_PASSWORD_ENV)
        .env("LAUNCHER_MANAGER_BOUND_PORT", gateway_port.to_string())
        .env(DAEMON_TOKEN_ENV, &token)
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    if !quota {
        command.arg("--no-background-quota");
    }
    let mut child = command.spawn()?;
    let mut event = Event::new("manager.worker_spawned");
    event.child_pid = child.id();
    event.emit();
    let startup = async {
        let mut line = String::new();
        let stdout = child
            .stdout
            .take()
            .context("missing child readiness pipe")?;
        BufReader::new(stdout.take(4096))
            .read_line(&mut line)
            .await?;
        let ready: DaemonReady = serde_json::from_str(&line)?;
        let address: SocketAddr = ready.address.parse()?;
        ensure!(
            Some(ready.pid) == child.id()
                && address.ip().is_loopback()
                && ready.protocol_version == PROTOCOL_VERSION,
            "worker readiness mismatch"
        );
        let mut endpoint = Endpoint {
            address,
            token,
            instance,
            epoch: None,
        };
        endpoint.epoch = endpoint.clone().probe().await?.epoch;
        Ok::<_, anyhow::Error>(endpoint)
    };
    let result = tokio::select! {
        result = timeout(STARTUP_TIMEOUT, startup) => result.context("worker readiness timed out").and_then(|v| v),
        _ = stop.wait_for(|stopping| *stopping!=Stop::Running) => Err(anyhow::anyhow!("shutdown during worker startup")),
    };
    match result {
        Ok(endpoint) => Ok((child, endpoint)),
        Err(error) => {
            let allow_kill = *stop.borrow() != Stop::Upgrade;
            stop_child(&mut child, allow_kill).await?;
            Err(error)
        }
    }
}

async fn stop_child(child: &mut Child, allow_kill: bool) -> Result<()> {
    if child.try_wait()?.is_none() {
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            // SAFETY: an unreaped child PID cannot be reassigned before wait.
            if unsafe { libc::kill(pid as i32, libc::SIGTERM) } < 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error.into());
                }
            }
        }
        // The caller has already explicitly requested service shutdown or
        // this child failed its initial probe. Never use this for an update.
        match timeout(STOP_TIMEOUT, child.wait()).await {
            Ok(status) => {
                status?;
            }
            Err(_) => {
                let mut event = Event::new("manager.worker_stop_timeout");
                event.child_pid = child.id();
                event.operation = Some(if allow_kill { "kill" } else { "wait" });
                event.warn();
                if allow_kill {
                    child.kill().await?;
                } else {
                    child.wait().await?;
                }
            }
        }
    }
    Ok(())
}

pub async fn supervise(
    root: PathBuf,
    release: PathBuf,
    instance: Uuid,
    gateway_port: u16,
    quota: bool,
    endpoint: watch::Sender<Option<Endpoint>>,
    mut stop: watch::Receiver<Stop>,
    started: oneshot::Sender<bool>,
) -> Result<()> {
    let mut started = Some(started);
    let mut failures = 0u32;
    loop {
        if *stop.borrow() != Stop::Running {
            break;
        }
        let launching = Instant::now();
        match launch(&root, &release, instance, gateway_port, quota, &mut stop).await {
            Ok((mut child, worker)) => {
                let child_pid = child.id();
                let mut event = Event::new("manager.worker_ready");
                event.child_pid = child_pid;
                event.elapsed_ms = Some(launching.elapsed().as_millis() as u64);
                event.count = Some(failures as usize + 1);
                event.emit();
                endpoint.send_replace(Some(worker));
                if let Some(ready) = started.take() {
                    let _ = ready.send(true);
                }
                let since = Instant::now();
                tokio::select! {
                    _ = stop.changed() => {
                        endpoint.send_replace(None);
                        let allow_kill=*stop.borrow()==Stop::Shutdown;
                        stop_child(&mut child,allow_kill).await?;
                        break;
                    }
                    result = child.wait() => {
                        endpoint.send_replace(None);
                        let status = result?;
                        let mut event = Event::new("manager.worker_exited");
                        event.child_pid = child_pid;
                        event.exit_code = status.code();
                        event.elapsed_ms = Some(since.elapsed().as_millis() as u64);
                        event.warn();
                    }
                }
                if since.elapsed() >= Duration::from_secs(60) {
                    failures = 0;
                }
            }
            Err(_) if *stop.borrow() != Stop::Running => break,
            Err(error) => {
                let mut event = super::failure("manager.worker_start_failed", "launch", &error);
                event.elapsed_ms = Some(launching.elapsed().as_millis() as u64);
                event.count = Some(failures as usize + 1);
                event.error();
                eprintln!("Launcher worker startup failed: {error}");
                if let Some(ready) = started.take() {
                    let _ = ready.send(false);
                }
            }
        }
        failures += 1;
        if failures >= 5 {
            Event::new("manager.worker_restart_limit").error();
            eprintln!("Launcher worker restart limit reached. Management remains available.");
            let _ = stop.changed().await;
            break;
        }
        let delay = Duration::from_secs(1 << (failures - 1));
        let mut event = Event::new("manager.worker_retry");
        event.count = Some(failures as usize);
        event.retry_ms = Some(delay.as_millis() as u64);
        event.emit();
        tokio::select! {
            _ = stop.changed() => break,
            _ = sleep(delay) => {}
        }
    }
    Ok(())
}

/// Only started after the entire release has passed verification. Wake on
/// worker replacement (including recovery from a failed first startup), not
/// on a periodic timer when healthy.
pub async fn activate_after_commit(mut worker: watch::Receiver<Option<Endpoint>>) {
    loop {
        let current = worker.borrow_and_update().clone();
        if let Some(endpoint) = current {
            for attempt in 0..3 {
                if endpoint.control("activate").await.is_ok() {
                    break;
                }
                if attempt == 2 {
                    Event::new("manager.scheduler_unavailable").error();
                    eprintln!("Launcher background scheduler unavailable");
                    break;
                }
                sleep(Duration::from_millis(250)).await;
            }
        }
        if worker.changed().await.is_err() {
            break;
        }
    }
}
