//! The public listener survives worker restarts. Only an authenticated
//! management request may ask for component versions or instance identity.
mod access;
mod coordinator;
mod gateway;
mod worker;
use anyhow::{Context, Result, bail, ensure};
use launcher_manager::{BUILD, Config, Selection, VERSION};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{env, fs, io::Write, path::PathBuf, sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::Semaphore, time::timeout};

const HANDSHAKE: Duration = Duration::from_secs(5);

struct Host {
    config: Config,
    root: PathBuf,
    access: Arc<access::Access>,
    maintenance: AtomicBool,
    authorization: tokio::sync::Mutex<()>,
    scheduler: tokio::sync::Notify,
    management: Semaphore,
    last_healthy: std::sync::Mutex<Option<launcher_client::management::HealthyWorker>>,
    rates: gateway::Rates,
    cancel: tokio::sync::Mutex<()>,
    worker: tokio::sync::watch::Receiver<Option<worker::Endpoint>>,
    cli_version: String,
    cli_build: String,
}

#[cfg(unix)]
async fn shutdown() -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    tokio::select! {
        _ = term.recv() => {},
        _ = int.recv() => {},
    }
    Ok(())
}
#[cfg(not(unix))]
async fn shutdown() -> Result<()> {
    tokio::signal::ctrl_c().await?;
    Ok(())
}

fn main() -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(16)
        .thread_keep_alive(Duration::from_secs(2))
        .build()?
        .block_on(run())
}

async fn run() -> Result<()> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    if args == ["--version", "--json"] {
        println!(
            "{}",
            json!({"schema":1,"managerVersion":VERSION,"buildId":BUILD,"managementProtocol":1})
        );
        return Ok(());
    }
    let [flag, directory] = args.as_slice() else {
        bail!("use launcher-daemon service run --instance NAME")
    };
    ensure!(flag == "--instance-root", "invalid manager arguments");
    let root = PathBuf::from(directory);
    ensure!(
        root.is_absolute() && !root.is_symlink(),
        "invalid instance directory"
    );
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join("manager.lock"))?;
    lock.try_lock()
        .context("another manager owns this instance")?;
    // An exec may succeed even when the candidate cannot bind, load its
    // credentials or start its CLI. No worker has been spawned at this point.
    // Send the same failure signal as for an unsuccessful worker probe,
    // retaining exclusive ownership through the exec into the bootstrap.
    let startup = async {
        let (selection, release) = Selection::current(&root)?;
        ensure!(
            selection.version == VERSION
                && selection.build_id == BUILD
                && release.join("launcher-manager").canonicalize()?
                    == env::current_exe()?.canonicalize()?,
            "unexpected manager build"
        );
        let config = Config::load(&root)?;
        let tls = config.tls()?;
        let listener = TcpListener::bind(config.bind).await?;
        let access = access::Access::load(&root)?;
        let cli = timeout(
            HANDSHAKE,
            tokio::process::Command::new(release.join("launcher-daemon"))
                .arg("--instance")
                .arg(root.file_name().context("instance name")?)
                .args(["--version", "--json"])
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        ensure!(cli.status.success(), "server CLI self-test failed");
        let cli: serde_json::Value = serde_json::from_slice(&cli.stdout)?;
        ensure!(
            cli["cliVersion"] == VERSION && cli["buildId"] == BUILD,
            "server CLI build mismatch"
        );
        Ok::<_, anyhow::Error>((release, config, tls, listener, access, cli))
    }
    .await;
    let (release, config, tls, listener, access, cli) = match startup {
        Ok(state) => state,
        Err(error) => {
            if launcher_manager::updates::verifying(&root)
                && matches!(launcher_manager::updates::health(&root, false), Ok(false))
            {
                launcher_manager::updates::handoff(&root)?;
            }
            return Err(error);
        }
    };
    let (endpoint, worker) = tokio::sync::watch::channel(None);
    let (stop, stop_rx) = tokio::sync::watch::channel(worker::Stop::Running);
    let (ready, started) = tokio::sync::oneshot::channel();
    let quota = config.background_quota;
    let host = Arc::new(Host {
        root: root.clone(),
        access,
        maintenance: AtomicBool::new(true),
        authorization: tokio::sync::Mutex::new(()),
        scheduler: tokio::sync::Notify::new(),
        management: Semaphore::new(12),
        last_healthy: std::sync::Mutex::new(None),
        rates: gateway::Rates::default(),
        cancel: tokio::sync::Mutex::new(()),
        config,
        worker,
        cli_version: cli["cliVersion"].as_str().unwrap().to_owned(),
        cli_build: cli["buildId"].as_str().unwrap().to_owned(),
    });
    let mut monitor = tokio::spawn(worker::supervise(
        root.clone(),
        release,
        host.config.instance_id,
        quota,
        endpoint,
        stop_rx,
        ready,
    ));
    let limit = Arc::new(Semaphore::new(64));
    let signal = shutdown();
    tokio::pin!(signal);
    let startup = async {
        let ready = started.await?;
        let state = host.validate_startup(ready).await;
        Ok::<_, anyhow::Error>((ready, state))
    };
    tokio::pin!(startup);
    let updates = host.clone().run_updates();
    tokio::pin!(updates);
    let mut report_startup = true;
    let mut upgrade = false;
    let mut active = false;
    loop {
        tokio::select! {
            result = &mut signal => {
                result?;
                break;
            }
            outcome = &mut monitor => {
                outcome??;
                bail!("worker supervisor stopped");
            }
            result = &mut updates, if active => {
                result?;
                upgrade = true;
                break;
            }
            result = &mut startup, if report_startup => {
                let (ready,status)=result?;
                match status {
                    Ok(false) => {upgrade=true;break;}
                    Ok(true) => {
                        active=true;
                        host.maintenance.store(false,Ordering::Release);
                        host.scheduler.notify_one();
                        if quota {
                            tokio::spawn(worker::activate_after_commit(host.worker.clone()));
                        }
                    }
                    Err(_) => {
                        eprintln!("Launcher update requires recovery. Business admission remains closed.");
                    }
                }
                // Management remains available even if initial startup failed.
                let announcement = json!({
                    "schema": 1,
                    "address": listener.local_addr()?.to_string(),
                    "tls": tls.is_some(),
                    "instanceId": host.config.instance_id,
                    "pid": std::process::id(),
                    "workerReady": ready && active,
                });
                println!("{announcement}");
                std::io::stdout().flush()?;
                report_startup = false;
            }
            accepted = listener.accept() => {
                let (socket, peer) = accepted?;
                let Ok(permit) = limit.clone().try_acquire_owned() else { continue };
                let host = host.clone();
                let tls = tls.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = socket.set_nodelay(true);
                    if let Some(tls) = tls {
                        if let Ok(Ok(stream)) = timeout(HANDSHAKE, tls.accept(socket)).await {
                            let _ = gateway::serve(stream, host, peer.ip()).await;
                        }
                    } else {
                        let _ = gateway::serve(socket, host, peer.ip()).await;
                    }
                });
            }
        }
    }
    drop(listener);
    host.maintenance.store(true, Ordering::Release);
    stop.send_replace(if upgrade {
        worker::Stop::Upgrade
    } else {
        worker::Stop::Shutdown
    });
    monitor.await??;
    if upgrade {
        // The lock is close-on-exec. Never run a second supervisor in parallel.
        launcher_manager::updates::handoff(&root)?;
    }
    Ok(())
}
