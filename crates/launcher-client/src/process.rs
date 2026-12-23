use std::collections::HashSet;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc;
use std::time::SystemTime;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use crossbeam_channel::{Receiver, Sender, unbounded};
use launcher_diagnostics::Event;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::client::describe_connection_failure;
use crate::{DaemonClient, ProbeError, management};
use launcher_protocol::{
    APP_EXECUTABLE_ENV, Command, DAEMON_TOKEN_ENV, DaemonReady, DaemonSettings, PROTOCOL_VERSION,
    ResponsePayload,
};
pub(crate) fn computer_use_host_key() -> Uuid {
    static KEY: std::sync::OnceLock<Uuid> = std::sync::OnceLock::new();
    *KEY.get_or_init(Uuid::new_v4)
}

const START_TIMEOUT: Duration = Duration::from_secs(15);
// Allow 300ms for socket shutdown before SIGTERM, 100ms for the listener
// poll, 250ms for pending saves and 250ms for PTYs, with 100ms to spare.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
#[cfg(unix)]
const SOCKET_SHUTDOWN_GRACE: Duration = Duration::from_millis(300);
const REBUILD_POLL_INTERVAL: Duration = Duration::from_millis(500);
pub const DEFAULT_EXPOSED_DAEMON_PORT: u16 = 34_123;

/// Desktop-owned launch configuration for the daemon it supervises.
///
/// Provider settings belong to the daemon and live in `settings.json`; this
/// is an app preference because it controls how the desktop launches its own
/// child process. The bearer token is intentionally stable across daemon-only
/// rebuilds and desktop relaunches so a configured web client keeps working.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct DaemonExposureSettings {
    pub enabled: bool,
    pub web_ui_enabled: bool,
    pub web_password: Option<launcher_protocol::web_password::WebPassword>,
    pub port: u16,
    pub allowed_origins: Vec<String>,
    pub token: String,
}

impl Default for DaemonExposureSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            web_ui_enabled: false,
            web_password: None,
            port: DEFAULT_EXPOSED_DAEMON_PORT,
            allowed_origins: vec!["http://localhost:3001".into()],
            token: Self::new_token(),
        }
    }
}

impl DaemonExposureSettings {
    pub fn new_token() -> String {
        Uuid::new_v4().simple().to_string()
    }

    pub fn ensure_token(&mut self) -> bool {
        if !self.token.trim().is_empty() {
            return false;
        }
        self.token = Self::new_token();
        true
    }

    pub fn allowed_origins_text(&self) -> String {
        self.allowed_origins.join(", ")
    }

    pub fn with_allowed_origins_text(mut self, text: &str) -> anyhow::Result<Self> {
        self.allowed_origins = parse_allowed_origins(text)?;
        Ok(self)
    }

    pub fn validate(mut self) -> anyhow::Result<Self> {
        if self.port == 0 {
            bail!("daemon port must be between 1 and 65535");
        }
        if self.token.trim().is_empty() {
            bail!("daemon authentication token is empty");
        }
        self.allowed_origins = parse_allowed_origins(&self.allowed_origins_text())?;
        Ok(self)
    }

    fn bind_address(&self) -> String {
        if self.enabled {
            format!("0.0.0.0:{}", self.port)
        } else {
            "127.0.0.1:0".into()
        }
    }
}

/// Parse the comma-separated exact browser origins edited by the desktop.
/// Browser Origin headers contain only an HTTP(S) origin, never a path.
pub fn parse_allowed_origins(text: &str) -> anyhow::Result<Vec<String>> {
    let mut origins = Vec::new();
    let mut seen = HashSet::new();
    for candidate in text
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let url = url::Url::parse(candidate)
            .with_context(|| format!("invalid browser origin {candidate:?}"))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            bail!(
                "browser origin {candidate:?} must be an exact http:// or https:// origin without a path"
            );
        }
        let origin = url.origin().ascii_serialization();
        if origin == "null" {
            bail!("browser origin {candidate:?} is not a network origin");
        }
        if seen.insert(origin.clone()) {
            origins.push(origin);
        }
    }
    Ok(origins)
}

pub struct DaemonProcess {
    client: DaemonClient,
    child: Child,
    // The child may have bound an ephemeral port. Reuse its actual address
    // and credentials only while we still supervise this exact process.
    address: std::net::SocketAddr,
    token: String,
    control: Option<Uuid>,
}

impl DaemonProcess {
    pub fn spawn(executable: &Path) -> anyhow::Result<Self> {
        Self::spawn_configured(executable, DaemonExposureSettings::default())
    }

    fn spawn_configured(
        executable: &Path,
        settings: DaemonExposureSettings,
    ) -> anyhow::Result<Self> {
        let started = Instant::now();
        let settings = settings.validate()?;
        let token = settings.token.clone();
        let app_executable =
            std::env::current_exe().context("could not locate Launcher executable")?;
        let mut command = ProcessCommand::new(executable);
        // The desktop is a GUI-subsystem binary on Windows, so a console
        // child would get a console window of its own. `stderr` still reaches
        // the app's inherited handle.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;

            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        command
            .arg("--bind")
            .arg(settings.bind_address())
            .arg("--parent-pid")
            .arg(std::process::id().to_string());
        if settings.enabled {
            command.arg("--allow-non-loopback");
        }
        let verifier_env = launcher_protocol::web_password::WEB_PASSWORD_ENV;
        command.env_remove(verifier_env);
        if settings.enabled && settings.web_ui_enabled {
            let password = settings
                .web_password
                .as_ref()
                .context("Web UI requires a password")?;
            command.env(verifier_env, serde_json::to_string(password)?);
        }
        for origin in &settings.allowed_origins {
            command.arg("--allow-origin").arg(origin);
        }
        let host_key = launcher_protocol::computer_use::HOST_KEY_ENV;
        command.env_remove(host_key);
        if cfg!(debug_assertions) {
            command.env(host_key, computer_use_host_key().to_string());
        }
        let control = Uuid::new_v4();
        let mut child = command
            .env(launcher_protocol::DESKTOP_CONTROL_ENV, control.to_string())
            .env(DAEMON_TOKEN_ENV, &token)
            .env(APP_EXECUTABLE_ENV, app_executable)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("could not launch {}", executable.display()))?;
        let stdout = child
            .stdout
            .take()
            .context("launcher-daemon did not expose its readiness stream")?;
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("launcher-daemon-ready".into())
            .spawn(move || {
                let mut line = String::new();
                let result = BufReader::new(stdout)
                    .read_line(&mut line)
                    .map_err(anyhow::Error::from)
                    .and_then(|bytes| {
                        if bytes == 0 {
                            bail!("launcher-daemon exited before becoming ready")
                        }
                        serde_json::from_str::<DaemonReady>(&line).map_err(anyhow::Error::from)
                    });
                let _ = ready_tx.send(result);
            })
            .context("could not start launcher-daemon readiness reader")?;
        let ready = match ready_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(ready)) => ready,
            Ok(Err(error)) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("timed out waiting for launcher-daemon: {error}");
            }
        };
        if ready.protocol_version != PROTOCOL_VERSION {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "daemon protocol {} does not match desktop protocol {}",
                ready.protocol_version,
                PROTOCOL_VERSION
            );
        }
        let client_address = match desktop_client_address(&ready.address) {
            Ok(address) => address,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        let client =
            match DaemonClient::connect_desktop_child(client_address, token.clone(), Vec::new()) {
                Ok(client) => client,
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error);
                }
            };
        let mut event = Event::new("daemon.child_ready");
        event.child_pid = Some(child.id());
        event.elapsed_ms = Some(started.elapsed().as_millis() as u64);
        event.emit();
        Ok(Self {
            client,
            child,
            address: client_address,
            token,
            control: Some(control),
        })
    }

    pub fn client(&self) -> DaemonClient {
        self.client.clone()
    }

    fn has_exited(&mut self) -> bool {
        let mut event = Event::new("daemon.child_exited");
        match self.child.try_wait() {
            Ok(None) => return false,
            Ok(Some(status)) => event.exit_code = status.code(),
            Err(error) => event.describe_error(&error),
        }
        event.child_pid = Some(self.child.id());
        event.warn();
        true
    }

    fn stop(&mut self) {
        let start = Instant::now();
        #[cfg(unix)]
        let mut signal_after = Some(if self.client.is_disconnected() {
            Duration::ZERO
        } else {
            SOCKET_SHUTDOWN_GRACE
        });
        if let Some(key) = self.control {
            if !self.client.is_disconnected() {
                let _ = control_child(
                    self.address,
                    key,
                    "shutdown",
                    &[],
                    Duration::from_millis(220),
                );
            }
        } else {
            self.client.shutdown();
        }
        let deadline = start + SHUTDOWN_TIMEOUT;
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {
                    // Shutdown is best-effort. A full outgoing queue or a
                    // transport failure after enqueue can lose it. SIGTERM
                    // sets the same shutdown flag on our still-unreaped child.
                    #[cfg(unix)]
                    if signal_after.is_some_and(|grace| start.elapsed() >= grace) {
                        unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
                        signal_after = None;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => break,
            }
        }
        let mut event = Event::new("daemon.child_force_stop");
        event.child_pid = Some(self.child.id());
        event.elapsed_ms = Some(start.elapsed().as_millis() as u64);
        event.warn();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

// Uses a fresh, bounded connection rather than an RPC on the subscriber:
// the dispatcher counts all queued and executing business RPCs as work.
fn control_child(
    address: std::net::SocketAddr,
    key: Uuid,
    action: &str,
    confirmed: &[String],
    timeout: Duration,
) -> anyhow::Result<Vec<String>> {
    let url = url::Url::parse(&format!("ws://{address}/v1"))?;
    let mut socket = crate::client::connect_socket(url, Instant::now() + timeout, true, 64 * 1024)?;
    let mut request = serde_json::json!({ "maintenance": action, "token": key });
    if !confirmed.is_empty() {
        request["confirmed"] = serde_json::json!(confirmed);
    }
    socket.send(tungstenite::Message::text(request.to_string()))?;
    let frame = socket.read()?;
    let _ = socket.close(None);
    Ok(serde_json::from_str(frame.to_text()?)?)
}

// Caller holds the supervisor restart lock, never the target lock across I/O.
fn child_maintenance(inner: &SupervisorInner, action: &str) -> anyhow::Result<Vec<String>> {
    control_supervised_child(inner, action, &[])
}

fn control_supervised_child(
    inner: &SupervisorInner,
    action: &str,
    confirmed: &[String],
) -> anyhow::Result<Vec<String>> {
    let (address, key, supports_confirmation) = match &*inner.target.lock() {
        DaemonTarget::Local(process) => (
            process.address,
            process.control.context("child control unavailable")?,
            process
                .client
                .daemon_info()
                .capabilities
                .iter()
                .any(|c| c == "desktopDrain"),
        ),
        _ => bail!("no desktop-managed daemon"),
    };
    anyhow::ensure!(
        confirmed.is_empty() || supports_confirmation,
        "child cannot confirm shutdown"
    );
    let result = control_child(address, key, action, confirmed, Duration::from_secs(3));
    if result.is_err() && action == "drain" {
        // A lost reply must not leave an otherwise healthy daemon paused.
        if control_child(address, key, "resume", &[], Duration::from_secs(1)).is_err()
            && supports_confirmation
        {
            inner.exit_state.store(RESUME, Ordering::Release);
        }
    }
    result
}

const RUNNING: u8 = 0;
const DRAINED: u8 = 1;
const RESUME: u8 = 2;

/// A short reservation between a successful drain and application exit.
/// Dropping the reservation (cancelled prompt, failed install or lost UI
/// callback) asks the supervisor thread to reopen admission on this child.
#[must_use]
pub struct ChildDrain(Option<Arc<AtomicU8>>);

impl ChildDrain {
    pub fn commit(mut self) {
        self.0.take();
    }
}

impl Drop for ChildDrain {
    fn drop(&mut self) {
        if let Some(state) = self.0.take() {
            state.store(RESUME, Ordering::Release);
        }
    }
}

pub enum ChildShutdown {
    Blocked(Vec<String>),
    Ready(ChildDrain),
}

fn desktop_client_address(address: &str) -> anyhow::Result<std::net::SocketAddr> {
    let address = address
        .parse::<std::net::SocketAddr>()
        .with_context(|| format!("launcher-daemon returned an invalid address {address:?}"))?;
    let ip = if address.ip().is_unspecified() {
        if address.is_ipv4() {
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        } else {
            std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        }
    } else {
        address.ip()
    };
    Ok(std::net::SocketAddr::new(ip, address.port()))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ExecutableStamp {
    modified: Option<SystemTime>,
    len: u64,
}

impl ExecutableStamp {
    fn read(path: &Path) -> anyhow::Result<Self> {
        let metadata = std::fs::metadata(path)
            .with_context(|| format!("could not inspect {}", path.display()))?;
        Ok(Self {
            modified: metadata.modified().ok(),
            len: metadata.len(),
        })
    }
}

enum SettingsUpdate {
    Save(DaemonClient),
    // Ordered behind prior saves, including a request already on the wire.
    Flush(smol::channel::Sender<()>),
}

struct SupervisorInner {
    executable: Option<PathBuf>,
    target: Mutex<DaemonTarget>,
    exposure: Mutex<Option<DaemonExposureSettings>>,
    restart: Mutex<()>,
    exit_state: Arc<AtomicU8>,
    settings: Mutex<DaemonSettings>,
    persisted_settings: Mutex<Option<DaemonSettings>>,
    settings_updates: Sender<SettingsUpdate>,
    client_updates: Mutex<Vec<Sender<DaemonClient>>>,
    running: AtomicBool,
    paused: AtomicBool,
    retry: Mutex<Option<std::thread::Thread>>,
    instance: Mutex<Option<Uuid>>,
    failure: Mutex<Option<ProbeError>>,
    command_errors: (
        smol::channel::Sender<(Uuid, String)>,
        smol::channel::Receiver<(Uuid, String)>,
    ),
}

enum DaemonTarget {
    Local(DaemonProcess),
    Restarting(DaemonClient),
    Remote {
        client: DaemonClient,
        address: String,
        token: String,
    },
}

impl DaemonTarget {
    fn client(&self) -> DaemonClient {
        match self {
            Self::Local(process) => process.client(),
            Self::Restarting(client) => client.clone(),
            Self::Remote { client, .. } => client.clone(),
        }
    }
}

/// Owns the current daemon and, in development, swaps it after a successful
/// rebuild without requiring the desktop process to relaunch.
#[derive(Clone)]
pub struct DaemonSupervisor {
    inner: Arc<SupervisorInner>,
}

impl DaemonSupervisor {
    pub fn spawn(executable: &Path, watch_for_rebuilds: bool) -> anyhow::Result<Self> {
        Self::spawn_configured(
            executable,
            watch_for_rebuilds,
            DaemonExposureSettings::default(),
        )
    }

    pub fn spawn_configured(
        executable: &Path,
        watch_for_rebuilds: bool,
        exposure: DaemonExposureSettings,
    ) -> anyhow::Result<Self> {
        let exposure = exposure.validate()?;
        let process = DaemonProcess::spawn_configured(executable, exposure.clone())?;
        let settings = read_settings(&process.client())?;
        let initial_stamp = ExecutableStamp::read(executable)?;
        let supervisor = Self::from_target(
            DaemonTarget::Local(process),
            Some(executable.to_owned()),
            Some(exposure),
            settings,
        )?;
        let weak_inner = Arc::downgrade(&supervisor.inner);
        std::thread::Builder::new()
            .name("launcher-daemon-supervisor".into())
            .spawn(move || monitor_daemon(weak_inner, Some(initial_stamp), watch_for_rebuilds))
            .context("could not start launcher-daemon supervisor")?;
        Ok(supervisor)
    }

    /// Connect to a daemon managed on another host (or by an external local
    /// service manager). Dropping the desktop never shuts this daemon down.
    pub fn connect(address: &str, token: String) -> anyhow::Result<Self> {
        let (client, _) = connect_remote(address, &token, None, Vec::new())?;
        let settings = read_settings(&client)?;
        Self::external(address, token, client, settings)
    }

    /// Desktop startup must remain usable when the remote service is down.
    /// Only actual authenticated clients are published to subscribers.
    pub fn connect_in_background(address: &str, token: String) -> anyhow::Result<Self> {
        DaemonClient::validate_address(address)?;
        if token.is_empty() {
            bail!("empty daemon token");
        }
        Self::external(
            address,
            token,
            DaemonClient::offline(),
            DaemonSettings::default(),
        )
    }

    fn external(
        address: &str,
        token: String,
        client: DaemonClient,
        settings: DaemonSettings,
    ) -> anyhow::Result<Self> {
        let supervisor = Self::from_target(
            DaemonTarget::Remote {
                client,
                address: address.to_owned(),
                token,
            },
            None,
            None,
            settings,
        )?;
        let weak_inner = Arc::downgrade(&supervisor.inner);
        std::thread::Builder::new()
            .name("launcher-remote-daemon-supervisor".into())
            .spawn(move || monitor_external(weak_inner))
            .context("could not start remote launcher-daemon supervisor")?;
        Ok(supervisor)
    }

    fn from_target(
        target: DaemonTarget,
        executable: Option<PathBuf>,
        exposure: Option<DaemonExposureSettings>,
        settings: DaemonSettings,
    ) -> anyhow::Result<Self> {
        let (settings_updates, settings_update_rx) = unbounded();
        let persisted = Some(settings.clone());
        let inner = Arc::new(SupervisorInner {
            executable,
            target: Mutex::new(target),
            exposure: Mutex::new(exposure),
            restart: Mutex::new(()),
            exit_state: Arc::new(AtomicU8::new(RUNNING)),
            settings: Mutex::new(settings),
            persisted_settings: Mutex::new(persisted),
            settings_updates,
            client_updates: Mutex::new(Vec::new()),
            running: AtomicBool::new(true),
            paused: AtomicBool::new(false),
            retry: Mutex::default(),
            instance: Mutex::default(),
            failure: Mutex::default(),
            command_errors: smol::channel::bounded(32),
        });
        let weak_inner = Arc::downgrade(&inner);
        std::thread::Builder::new()
            .name("launcher-daemon-settings".into())
            .spawn(move || persist_settings(weak_inner, settings_update_rx))
            .context("could not start launcher-daemon settings writer")?;
        Ok(Self { inner })
    }

    pub fn client(&self) -> DaemonClient {
        self.inner.target.lock().client()
    }

    /// Subscribe to the active daemon connection. The current client is sent
    /// immediately, followed by each replacement after a managed restart.
    pub fn subscribe_clients(&self) -> Receiver<DaemonClient> {
        let (updates, receiver) = unbounded();
        // Holding the target lock through registration makes the initial send
        // atomic with respect to replacement: a subscriber sees either the old
        // client followed by the new one, or the new client directly.
        let target = self.inner.target.lock();
        self.inner.client_updates.lock().push(updates.clone());
        let client = target.client();
        if !client.is_disconnected() {
            let _ = updates.send(client);
        }
        receiver
    }

    /// Background callers only. A loopback URL (or a matching filename)
    /// cannot distinguish a tunnel or an isolated filesystem namespace.
    pub fn can_reference_device_paths(&self) -> bool {
        use crate::{WorkspaceClient, WorkspaceOperation, WorkspaceResult};
        use std::io::Write as _;
        let client = self.client();
        if client.is_disconnected() {
            return false;
        }
        if !self.is_remote() {
            return true;
        }
        if !client
            .daemon_info()
            .capabilities
            .iter()
            .any(|c| c == "hostWorkspace")
        {
            return false;
        }
        let challenge = Uuid::new_v4();
        let proof = Uuid::new_v4();
        let path = std::env::temp_dir().join(format!(".launcher-host-{challenge}"));
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let Ok(mut file) = options.open(&path) else {
            return false;
        };
        let written = file.write_all(proof.to_string().as_bytes()).is_ok();
        drop(file);
        let verified = written
            && matches!(
                WorkspaceClient::new(client.clone()).request(WorkspaceOperation::VerifyLocalHost { challenge }),
                Ok(WorkspaceResult::LocalHostProof { proof: answer }) if proof == answer
            );
        let _ = std::fs::remove_file(path);
        verified && client.same_connection(&self.client()) && !client.is_disconnected()
    }

    pub fn is_remote(&self) -> bool {
        self.inner.executable.is_none()
    }

    fn remote_credentials(&self) -> Result<(String, String), ProbeError> {
        match &*self.inner.target.lock() {
            DaemonTarget::Remote { address, token, .. } => Ok((address.clone(), token.clone())),
            _ => Err(ProbeError::NotManaged),
        }
    }

    /// Background callers only. Authentication remains inside the supervisor.
    pub fn service_status(&self) -> Result<management::Status, ProbeError> {
        let (address, token) = self.remote_credentials()?;
        let expected = *self.inner.instance.lock();
        let expected = expected.or(crate::persistence::service_binding(&address, None)?);
        let status = management::status(&address, &token, expected, Duration::from_secs(8))?;
        if let Some(id) = status.instance_id {
            crate::persistence::service_binding(&address, Some(id))?;
            let mut pin = self.inner.instance.lock();
            if pin.is_some_and(|previous| previous != id) {
                return Err(ProbeError::InstanceMismatch);
            }
            *pin = Some(id);
        }
        Ok(status)
    }

    pub fn service_action(
        &self,
        action: serde_json::Value,
    ) -> Result<serde_json::Value, ProbeError> {
        let (address, token) = self.remote_credentials()?;
        let id = self.inner.instance.lock().ok_or(ProbeError::NotManaged)?;
        management::action(&address, &token, id, action, Duration::from_secs(30))
    }

    pub fn has_pending_settings(&self) -> bool {
        let Some(desired) = self.inner.settings.try_lock() else {
            return true;
        };
        let Some(saved) = self.inner.persisted_settings.try_lock() else {
            return true;
        };
        saved.as_ref() != Some(&*desired)
    }

    pub fn pause_for_update(&self) -> bool {
        if !self.is_remote() {
            return false;
        }
        let target = self.inner.target.lock();
        self.inner.paused.store(true, Ordering::Release);
        if !target.client().pause_if_idle() {
            self.inner.paused.store(false, Ordering::Release);
            return false;
        }
        true
    }

    pub fn resume_connection(&self) {
        self.inner.paused.store(false, Ordering::Release);
        *self.inner.failure.lock() = None;
        if let Some(thread) = self.inner.retry.lock().as_ref() {
            thread.unpark();
        }
    }

    pub fn command_errors(&self) -> smol::channel::Receiver<(Uuid, String)> {
        self.inner.command_errors.1.clone()
    }

    pub fn report_command_error(&self, session: Uuid, error: String) {
        let _ = self.inner.command_errors.0.try_send((session, error));
        self.client().retry_snapshots(HashSet::from([session]));
    }

    pub fn connection_error(&self) -> Option<ProbeError> {
        *self.inner.failure.lock()
    }

    pub fn settings(&self) -> DaemonSettings {
        self.inner.settings.lock().clone()
    }

    /// Read host-wide counts, including background tasks and terminals that
    /// have never been attached to this desktop. Background callers only.
    pub fn child_blockers(&self) -> anyhow::Result<Vec<String>> {
        let _restart = self.inner.restart.lock();
        child_maintenance(&self.inner, "inspect")
    }

    /// Fence new jobs and connections while the desktop hands off an update
    /// or quits. Only pass counts explicitly confirmed in a quit prompt.
    /// Must be called in the background, never from the UI thread.
    pub fn drain_child(&self, confirmed: &[String]) -> anyhow::Result<ChildShutdown> {
        let _restart = self.inner.restart.lock();
        let state = &self.inner.exit_state;
        anyhow::ensure!(
            state.load(Ordering::Acquire) == RUNNING,
            "child maintenance in progress"
        );
        let blockers = control_supervised_child(&self.inner, "drain", confirmed)?;
        if !blockers.is_empty() {
            return Ok(ChildShutdown::Blocked(blockers));
        }
        state.store(DRAINED, Ordering::Release);
        Ok(ChildShutdown::Ready(ChildDrain(Some(state.clone()))))
    }

    /// Restart only the desktop-managed daemon with a new listener policy.
    /// The caller should run this off the UI thread.
    pub fn reconfigure(&self, exposure: DaemonExposureSettings) -> anyhow::Result<()> {
        let exposure = exposure.validate()?;
        let executable = self
            .inner
            .executable
            .as_ref()
            .context("the connected daemon is managed outside Launcher Desktop")?
            .clone();
        let _restart = self.inner.restart.lock();
        anyhow::ensure!(
            self.inner.exit_state.load(Ordering::Acquire) == RUNNING,
            "child maintenance in progress"
        );
        let previous = self
            .inner
            .exposure
            .lock()
            .clone()
            .context("managed daemon launch settings are unavailable")?;
        anyhow::ensure!(!self.has_pending_settings(), "pending settings writes");
        let blockers = child_maintenance(&self.inner, "drain")?;
        anyhow::ensure!(blockers.is_empty(), "daemon busy ({})", blockers.join(", "));
        match replace_local_daemon(&self.inner, &executable, &exposure) {
            Ok(()) => {
                *self.inner.exposure.lock() = Some(exposure);
                queue_settings_refresh(&self.inner);
                Ok(())
            }
            Err(error) => {
                let restore = replace_local_daemon(&self.inner, &executable, &previous);
                if restore.is_ok() {
                    queue_settings_refresh(&self.inner);
                    Err(error)
                } else {
                    Err(error.context(format!(
                        "the previous daemon configuration also failed to restart: {:#}",
                        restore.unwrap_err()
                    )))
                }
            }
        }
    }

    /// Queue a daemon settings update without blocking the desktop UI thread.
    pub fn update_settings(&self, settings: DaemonSettings) -> anyhow::Result<()> {
        let target = self.inner.target.lock();
        let client = target.client();
        anyhow::ensure!(!client.is_disconnected(), "The daemon is offline");
        anyhow::ensure!(
            client
                .daemon_info()
                .capabilities
                .iter()
                .any(|c| c == "conditionalSettings"),
            "Update the daemon before editing settings"
        );
        let mut desired = self.inner.settings.lock();
        // An earlier toggle may still be in flight, even if this new value
        // happens to match the last acknowledged document.
        if *desired == settings && self.inner.persisted_settings.lock().as_ref() == Some(&settings)
        {
            return Ok(());
        }
        *desired = settings;
        self.inner
            .settings_updates
            .send(SettingsUpdate::Save(client))
            .map_err(|_| anyhow::anyhow!("launcher-daemon settings writer is closed"))
    }

    /// Wait for edits already submitted by settings controls. Never create
    /// a write from the UI's copy, which can still be an offline placeholder.
    pub fn flush_settings_on_quit(&self) -> impl Future<Output = anyhow::Result<()>> + use<> {
        // The last window (and its supervisor) can disappear before GPUI
        // polls this future. The settings writer owns only a Weak reference.
        let keep_alive = self.clone();
        let (reply, done) = smol::channel::bounded(1);
        let _ = self
            .inner
            .settings_updates
            .send(SettingsUpdate::Flush(reply));
        async move {
            let result = smol::future::race(
                async {
                    done.recv()
                        .await
                        .context("launcher-daemon settings writer stopped")
                },
                async {
                    smol::Timer::after(Duration::from_millis(150)).await;
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "daemon settings not acknowledged before quit",
                    )
                    .into())
                },
            )
            .await;
            // Releasing the last managed child can wait for process teardown.
            smol::unblock(move || drop(keep_alive)).detach();
            result
        }
    }

    /// Record a settings snapshot observed from the daemon (e.g. saved by another
    /// client) so a subsequent local daemon restart does not overwrite it with an
    /// older cached copy.
    pub fn sync_observed_settings(&self, settings: DaemonSettings) {
        // A queued Save must not see a new desired value with an old ACK.
        let mut desired = self.inner.settings.lock();
        *desired = settings.clone();
        *self.inner.persisted_settings.lock() = Some(settings);
    }
}

impl Drop for DaemonSupervisor {
    fn drop(&mut self) {
        if Arc::strong_count(&self.inner) == 1 {
            self.inner.running.store(false, Ordering::Release);
        }
    }
}

fn remote_backoff(failures: u32, jitter: u8) -> Duration {
    let base = (500u64 << failures.min(6)).min(24_000);
    Duration::from_millis(base + base * u64::from(jitter) / 1020)
}

// Do not publish a socket, read settings, or persist a first-use binding
// until the business and management endpoints agree. Older v9 gateways
// lack instanceId in Hello, so also match the authenticated worker epoch.
fn connect_remote(
    address: &str,
    token: &str,
    pinned: Option<Uuid>,
    cursors: Vec<crate::ReplayCursor>,
) -> anyhow::Result<(DaemonClient, Option<Uuid>)> {
    let pinned = match pinned {
        Some(id) => Some(id),
        None => crate::persistence::service_binding(address, None)?,
    };
    let prior = pinned
        .map(|id| management::status(address, token, Some(id), Duration::from_secs(8)))
        .transpose()?;
    let client = DaemonClient::connect_pinned(address, token.to_owned(), cursors, pinned)?;
    if client.daemon_info().installation_kind != Some(crate::InstallationKind::Managed) {
        return Ok((client, None));
    }
    let status = match prior {
        Some(s) => s,
        None => management::status(address, token, None, Duration::from_secs(8))?,
    };
    let id = matching_instance(client.daemon_info(), &status)?;
    crate::persistence::service_binding(address, Some(id))?;
    Ok((client, Some(id)))
}

fn matching_instance(
    info: &crate::DaemonInfo,
    status: &management::Status,
) -> Result<Uuid, ProbeError> {
    let id = status.instance_id.ok_or(ProbeError::InstanceMismatch)?;
    if id.is_nil() || info.instance_id.is_some_and(|observed| observed != id) {
        return Err(ProbeError::InstanceMismatch);
    }
    // A worker can legitimately restart between the two handshakes.
    if info.epoch.is_none() || info.epoch != status.epoch {
        return Err(ProbeError::Connection);
    }
    Ok(id)
}

// A local retry runs twice a second. Sample repeated failures at powers of
// two so an unattended offline desktop doesn't crowd out its original error.
fn retry_failed(operation: &'static str, failures: u32, delay: Duration, error: &anyhow::Error) {
    if failures.is_power_of_two() {
        let mut event = Event::new("connection.retry_scheduled");
        event.operation = Some(operation);
        event.count = Some(failures as usize);
        event.retry_ms = Some(delay.as_millis() as u64);
        describe_connection_failure(&mut event, error);
        event.warn();
    }
}

fn monitor_external(weak: std::sync::Weak<SupervisorInner>) {
    let mut failures = 0;
    let mut delay = Duration::ZERO;
    loop {
        if !delay.is_zero() {
            std::thread::park_timeout(delay);
        }
        let Some(inner) = weak.upgrade() else {
            return;
        };
        *inner.retry.lock() = Some(std::thread::current());
        if !inner.running.load(Ordering::Acquire) {
            return;
        }
        delay = REBUILD_POLL_INTERVAL;
        if inner.paused.load(Ordering::Acquire) || inner.failure.lock().is_some() {
            delay = Duration::from_secs(30);
            continue;
        }
        let (previous, address, token) = match &*inner.target.lock() {
            DaemonTarget::Remote {
                client,
                address,
                token,
            } if client.is_disconnected() => (client.clone(), address.clone(), token.clone()),
            _ => continue,
        };
        let instance = *inner.instance.lock();
        drop(inner);
        let attempt = (|| -> anyhow::Result<_> {
            let (client, instance) =
                connect_remote(&address, &token, instance, previous.last_sequences())?;
            client.restore_resync_sessions(previous.interrupted_snapshots());
            let settings = read_settings(&client)?;
            Ok((client, settings, instance))
        })();
        let Some(inner) = weak.upgrade() else {
            return;
        };
        match attempt {
            Ok((client, settings, instance)) => {
                let mut target = inner.target.lock();
                if inner.paused.load(Ordering::Acquire)
                    || !target.client().same_connection(&previous)
                {
                    continue;
                }
                let mut event = Event::new("connection.remote_ready");
                event.count = Some(failures as usize);
                event.emit();
                failures = 0;
                if let Some(id) = instance {
                    *inner.instance.lock() = Some(id);
                }
                {
                    let mut desired = inner.settings.lock();
                    let mut persisted = inner.persisted_settings.lock();
                    // A pending edit belongs to the old connection. It must
                    // never be rebased onto an unseen document on reconnect.
                    *desired = settings.clone();
                    *persisted = Some(settings);
                }
                *target = DaemonTarget::Remote {
                    client: client.clone(),
                    address,
                    token,
                };
                inner
                    .client_updates
                    .lock()
                    .retain(|subscriber| subscriber.send(client.clone()).is_ok());
            }
            Err(error) => {
                if let Some(
                    problem @ (ProbeError::Authentication
                    | ProbeError::Protocol
                    | ProbeError::InvalidAddress
                    | ProbeError::InvalidResponse
                    | ProbeError::InstanceMismatch
                    | ProbeError::NotManaged),
                ) = error.downcast_ref::<ProbeError>()
                {
                    *inner.failure.lock() = Some(*problem);
                    let mut event = Event::new("connection.retry_stopped");
                    describe_connection_failure(&mut event, &error);
                    event.error();
                } else {
                    delay = remote_backoff(failures, Uuid::new_v4().as_bytes()[0]);
                    failures = failures.saturating_add(1);
                    retry_failed("remote", failures, delay, &error);
                }
            }
        }
    }
}

fn monitor_daemon(
    weak_inner: std::sync::Weak<SupervisorInner>,
    mut active_stamp: Option<ExecutableStamp>,
    watch_for_rebuilds: bool,
) {
    let mut failures = 0u32;
    loop {
        std::thread::sleep(REBUILD_POLL_INTERVAL);
        let Some(inner) = weak_inner.upgrade() else {
            return;
        };
        if !inner.running.load(Ordering::Acquire) {
            return;
        }
        // A concurrent reconfiguration temporarily leaves a Restarting target.
        // Don't mistake that intermediate state for a failed process and
        // immediately tear down the replacement (and its new terminals).
        let Some(restart) = inner.restart.try_lock() else {
            continue;
        };
        let (process_exited, reconnect) = match &mut *inner.target.lock() {
            DaemonTarget::Local(process) => {
                let exited = process.has_exited();
                let reconnect = (!exited && process.client.is_disconnected())
                    .then(|| (process.client(), process.address, process.token.clone()));
                (exited, reconnect)
            }
            DaemonTarget::Restarting(_) => (true, None),
            DaemonTarget::Remote { .. } => continue,
        };
        match inner.exit_state.load(Ordering::Acquire) {
            DRAINED => continue,
            RESUME => {
                if !process_exited && child_maintenance(&inner, "resume").is_err() {
                    continue;
                }
                inner.exit_state.store(RUNNING, Ordering::Release);
            }
            _ => {}
        }
        let Some(executable) = inner.executable.as_ref() else {
            return;
        };
        let observed_stamp = watch_for_rebuilds
            .then(|| ExecutableStamp::read(executable).ok())
            .flatten();
        let executable_changed = watch_for_rebuilds
            && observed_stamp.is_some_and(|observed| Some(observed) != active_stamp);
        if !process_exited && !executable_changed {
            drop(restart);
            if let Some((previous, address, token)) = reconnect {
                // Never hold the target lock or keep the supervisor alive
                // across a potentially slow handshake. Reconfiguration may
                // have replaced this child by the time the socket is ready.
                drop(inner);
                let client = match DaemonClient::connect_desktop_child(
                    address,
                    token,
                    previous.last_sequences(),
                ) {
                    Ok(client) => client,
                    Err(error) => {
                        failures = failures.saturating_add(1);
                        retry_failed("local", failures, REBUILD_POLL_INTERVAL, &error);
                        continue;
                    }
                };
                if previous.daemon_info().epoch.is_none()
                    || client.daemon_info().epoch != previous.daemon_info().epoch
                    || client.daemon_info().instance_id != previous.daemon_info().instance_id
                {
                    failures = failures.saturating_add(1);
                    retry_failed(
                        "local",
                        failures,
                        REBUILD_POLL_INTERVAL,
                        &ProbeError::InstanceMismatch.into(),
                    );
                    continue;
                }
                client.restore_resync_sessions(previous.interrupted_snapshots());
                let Some(inner) = weak_inner.upgrade() else {
                    return;
                };
                let mut target = inner.target.lock();
                let DaemonTarget::Local(process) = &mut *target else {
                    continue;
                };
                if !inner.running.load(Ordering::Acquire)
                    || !process.client.same_connection(&previous)
                    || process.has_exited()
                    || client.is_disconnected()
                {
                    continue;
                }
                process.client = client.clone();
                inner
                    .client_updates
                    .lock()
                    .retain(|subscriber| subscriber.send(client.clone()).is_ok());
                drop(target);
                let mut event = Event::new("connection.local_resumed");
                event.count = Some(failures as usize);
                event.emit();
                failures = 0;
            }
            continue;
        }
        let Some(exposure) = inner.exposure.lock().clone() else {
            return;
        };
        if !process_exited
            && executable_changed
            && !child_maintenance(&inner, "drain").is_ok_and(|counts| counts.is_empty())
        {
            // Defer hot replacement while a detached turn or PTY still runs.
            continue;
        }
        match replace_local_daemon(&inner, executable, &exposure) {
            Ok(()) => {
                let mut event = Event::new("daemon.restarted");
                event.source = Some(if executable_changed {
                    "rebuild"
                } else {
                    "recovery"
                });
                event.count = Some(failures as usize);
                event.emit();
                failures = 0;
            }
            Err(error) => {
                failures = failures.saturating_add(1);
                retry_failed("restart", failures, REBUILD_POLL_INTERVAL, &error);
                continue;
            }
        }
        queue_settings_refresh(&inner);
        if let Some(observed_stamp) = observed_stamp {
            active_stamp = Some(observed_stamp);
        }
        drop(restart);
        drop(inner);
    }
}

fn replace_local_daemon(
    inner: &SupervisorInner,
    executable: &Path,
    exposure: &DaemonExposureSettings,
) -> anyhow::Result<()> {
    let previous = {
        let mut target = inner.target.lock();
        match &*target {
            DaemonTarget::Remote { .. } => {
                bail!("the connected daemon is managed outside Launcher Desktop")
            }
            DaemonTarget::Restarting(_) => None,
            DaemonTarget::Local(process) => {
                let disconnected = process.client();
                let previous =
                    std::mem::replace(&mut *target, DaemonTarget::Restarting(disconnected));
                match previous {
                    DaemonTarget::Local(process) => Some(process),
                    _ => unreachable!("local daemon target changed while locked"),
                }
            }
        }
    };
    // Dropping can wait briefly for graceful shutdown, but the target lock is
    // already released so UI actions never block behind process teardown.
    drop(previous);
    let replacement = DaemonProcess::spawn_configured(executable, exposure.clone())?;
    let client = replacement.client();
    *inner.target.lock() = DaemonTarget::Local(replacement);
    inner
        .client_updates
        .lock()
        .retain(|subscriber| subscriber.send(client.clone()).is_ok());
    Ok(())
}

fn queue_settings_refresh(inner: &SupervisorInner) {
    // Never write a cached desktop snapshot into a freshly restarted daemon.
    let client = inner.target.lock().client();
    if let Ok(settings) = read_settings(&client) {
        let target = inner.target.lock();
        if target.client().same_connection(&client) {
            let mut desired = inner.settings.lock();
            let mut persisted = inner.persisted_settings.lock();
            *desired = settings.clone();
            *persisted = Some(settings);
        }
    }
}

fn read_settings(client: &DaemonClient) -> anyhow::Result<DaemonSettings> {
    match client.request(Uuid::nil(), Uuid::nil(), Command::GetSettings)? {
        ResponsePayload::Settings { settings } => Ok(settings),
        _ => bail!("launcher-daemon returned an invalid settings response"),
    }
}

fn persist_settings(
    weak_inner: std::sync::Weak<SupervisorInner>,
    updates: Receiver<SettingsUpdate>,
) {
    while let Ok(update) = updates.recv() {
        let client = match update {
            SettingsUpdate::Flush(reply) => {
                let _ = reply.try_send(());
                continue;
            }
            SettingsUpdate::Save(client) => client,
        };
        let Some(inner) = weak_inner.upgrade() else {
            return;
        };
        if !inner.running.load(Ordering::Acquire) {
            return;
        }
        let (settings, baseline) = {
            let target = inner.target.lock();
            if !target.client().same_connection(&client) {
                let _ = inner.command_errors.0.try_send((
                    Uuid::nil(),
                    "Host connection changed. Reload settings.".into(),
                ));
                continue;
            }
            let desired = inner.settings.lock();
            let mut saved = inner.persisted_settings.lock();
            if saved.as_ref() == Some(&*desired) {
                continue;
            }
            // Taking the baseline keeps a revert pending until the earlier
            // request is acknowledged. This writer processes edits in order.
            let Some(base) = saved.take() else {
                let _ = inner
                    .command_errors
                    .0
                    .try_send((Uuid::nil(), "Refresh host settings before editing".into()));
                continue;
            };
            (desired.clone(), base)
        };
        let result = client.request(
            Uuid::nil(),
            Uuid::nil(),
            Command::PatchSettings {
                base: baseline.clone(),
                settings: settings.clone(),
            },
        );
        let target = inner.target.lock();
        if !target.client().same_connection(&client) {
            let _ = inner.command_errors.0.try_send((
                Uuid::nil(),
                "Host connection changed. Check settings before retrying.".into(),
            ));
            continue;
        }
        match result {
            Ok(ResponsePayload::Settings { .. }) => {
                // A queued edit was made against the UI's document, which
                // may not yet show concurrent changes returned in the reply.
                *inner.persisted_settings.lock() = Some(settings);
            }
            result => {
                let message = result
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "Invalid daemon settings response".into());
                let _ = inner.command_errors.0.try_send((Uuid::nil(), message));
                *inner.settings.lock() = baseline.clone();
                *inner.persisted_settings.lock() = Some(baseline);
            }
        }
        drop(target);
        client.refresh_observed_settings();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_child_exit_requests_resume_but_a_committed_quit_stays_drained() {
        let state = Arc::new(AtomicU8::new(DRAINED));
        drop(ChildDrain(Some(state.clone())));
        assert_eq!(state.load(Ordering::Acquire), RESUME);
        state.store(DRAINED, Ordering::Release);
        ChildDrain(Some(state.clone())).commit();
        assert_eq!(state.load(Ordering::Acquire), DRAINED);
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_flushes_the_socket_before_signalling_an_unresponsive_child() {
        use serde_json::json;
        use std::os::unix::process::ExitStatusExt as _;
        use tungstenite::Message;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut socket = tungstenite::accept(tcp).unwrap();
            let _hello = socket.read().unwrap();
            socket
                .send(Message::Text(
                    json!({"type":"hello","protocolVersion": PROTOCOL_VERSION,
                    "daemonVersion":"test","epoch":Uuid::new_v4()})
                    .to_string()
                    .into(),
                ))
                .unwrap();
            let message = socket.read().unwrap();
            assert!(matches!(
                serde_json::from_str(message.to_text().unwrap()).unwrap(),
                launcher_protocol::ClientMessage::Shutdown
            ));
            // The transport closed without notifying the supervised process.
        });
        let client = DaemonClient::connect_desktop_child(address, "test".into(), vec![]).unwrap();
        let child = ProcessCommand::new("/bin/sleep").arg("15").spawn().unwrap();
        let mut process = DaemonProcess {
            client,
            child,
            address,
            control: None,
            token: "test".into(),
        };
        assert!(!process.client.is_disconnected());
        let start = Instant::now();
        process.stop();
        assert!(start.elapsed() >= SOCKET_SHUTDOWN_GRACE);
        assert_eq!(process.child.wait().unwrap().signal(), Some(libc::SIGTERM));
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn local_supervisor_recovers_socket_only_for_original_child_epoch() {
        use serde_json::{Value, json};
        use std::os::unix::process::ExitStatusExt as _;
        use tungstenite::Message;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let epoch = Uuid::new_v4();
        let cursor = crate::ReplayCursor {
            session_id: Uuid::new_v4(),
            runtime_id: Uuid::new_v4(),
            epoch,
            sequence: 42,
        };
        let resume = json!([cursor]);
        let (closed, close) = mpsc::channel();
        let server = std::thread::spawn(move || {
            for actual in [epoch, Uuid::new_v4(), epoch] {
                let (tcp, _) = listener.accept().unwrap();
                tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut ws = tungstenite::accept(tcp).unwrap();
                let hello: Value =
                    serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
                assert_eq!(hello["token"], "test");
                assert_eq!(hello["resumeFrom"], resume);
                ws.send(Message::Text(
                    json!({"type":"hello","protocolVersion": PROTOCOL_VERSION,
                        "daemonVersion":"test","epoch":actual})
                    .to_string()
                    .into(),
                ))
                .unwrap();
                if actual == epoch {
                    close.recv_timeout(Duration::from_secs(5)).unwrap();
                } else {
                    // Keep this socket live until the supervisor rejects it.
                    assert!(matches!(ws.read(), Ok(Message::Close(_)) | Err(_)));
                }
            }
        });
        let client =
            DaemonClient::connect_desktop_child(address, "test".into(), vec![cursor]).unwrap();
        // A separate child represents the live daemon even when its transport
        // has vanished. The supervisor must never respawn it in this test.
        let child = ProcessCommand::new("/bin/sleep").arg("15").spawn().unwrap();
        let pid = child.id();
        let process = DaemonProcess {
            child,
            client,
            address,
            control: None,
            token: "test".into(),
        };
        let supervisor = DaemonSupervisor::from_target(
            DaemonTarget::Local(process),
            Some("/nonexistent/launcher-daemon".into()),
            Some(DaemonExposureSettings::default()),
            DaemonSettings::default(),
        )
        .unwrap();
        let updates = supervisor.subscribe_clients();
        let previous = updates.recv_timeout(Duration::from_secs(1)).unwrap();
        let weak = Arc::downgrade(&supervisor.inner);
        let monitor = std::thread::spawn(move || monitor_daemon(weak, None, false));
        closed.send(()).unwrap();
        let client = updates.recv_timeout(Duration::from_secs(4)).unwrap();
        assert!(!client.same_connection(&previous));
        assert!(client.same_connection(&supervisor.client()));
        assert_eq!(client.daemon_info().epoch, Some(epoch));
        assert!(!client.is_disconnected());
        supervisor.inner.running.store(false, Ordering::Release);
        monitor.join().unwrap();
        closed.send(()).unwrap();
        server.join().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !client.is_disconnected() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(client.is_disconnected());
        let mut target = supervisor.inner.target.lock();
        let DaemonTarget::Local(process) = &mut *target else {
            panic!("child replaced")
        };
        assert_eq!(process.child.id(), pid);
        process.stop();
        assert_eq!(process.child.wait().unwrap().signal(), Some(libc::SIGTERM));
    }

    #[test]
    fn offline_start_waits_for_authenticated_settings_and_manual_retry() {
        use serde_json::{Value, json};
        use tungstenite::Message;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let daemon = DaemonSupervisor::connect_in_background(&address, "test".into()).unwrap();
        let updates = daemon.subscribe_clients();
        assert!(updates.try_recv().is_err());
        let accept = || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut ws = tungstenite::accept(tcp).unwrap();
            let _hello = ws.read().unwrap();
            ws
        };
        let mut ws = accept();
        ws.send(Message::Text(
            json!({"type":"rejected","message":"authentication failed"})
                .to_string()
                .into(),
        ))
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while daemon.connection_error().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(daemon.connection_error(), Some(ProbeError::Authentication));
        assert!(daemon.client().is_disconnected());
        assert!(daemon.update_settings(DaemonSettings::default()).is_err());
        smol::block_on(daemon.flush_settings_on_quit()).unwrap();
        assert!(updates.try_recv().is_err());
        daemon.resume_connection();
        let mut ws = accept();
        ws.send(Message::Text(
            json!({"type":"hello","protocolVersion":9,"daemonVersion":"test"})
                .to_string()
                .into(),
        ))
        .unwrap();
        let request: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(request["command"]["type"], "getSettings");
        assert!(updates.try_recv().is_err());
        let remote = DaemonSettings {
            computer_use_enabled: true,
            ..DaemonSettings::default()
        };
        ws.send(Message::Text(
            json!({"type":"response","requestId":request["requestId"],
            "outcome":{"status":"ok","payload":{"type":"settings","settings":remote}}})
            .to_string()
            .into(),
        ))
        .unwrap();
        assert!(
            updates
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .same_connection(&daemon.client())
        );
        assert_eq!(daemon.connection_error(), None);
        // The desktop may quit before consuming the first settings refresh.
        // A write of the placeholder would hang here: this peer sends no ACK.
        smol::block_on(daemon.flush_settings_on_quit()).unwrap();
        assert_eq!(daemon.settings(), remote);
        assert!(!daemon.has_pending_settings());
    }

    #[test]
    fn quit_waits_for_a_pending_settings_revert_without_resending_it() {
        use serde_json::{Value, json};
        use tungstenite::Message;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let connect =
            std::thread::spawn(move || DaemonSupervisor::connect(&address, "test".into()));
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut ws = tungstenite::accept(tcp).unwrap();
        let _hello = ws.read().unwrap();
        ws.send(Message::text(
            json!({"type":"hello","protocolVersion":9,"daemonVersion":"test","capabilities":["conditionalSettings"]}).to_string(),
        ))
        .unwrap();
        let read = |ws: &mut tungstenite::WebSocket<std::net::TcpStream>| -> Value {
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap()
        };
        let reply = |request: &Value, payload: Value| {
            Message::text(
                json!({"type":"response","requestId":request["requestId"],
                "outcome":{"status":"ok","payload":payload}})
                .to_string(),
            )
        };
        let initial = read(&mut ws);
        assert_eq!(initial["command"]["type"], "getSettings");
        let baseline = DaemonSettings::default();
        ws.send(reply(
            &initial,
            json!({"type":"settings","settings":baseline}),
        ))
        .unwrap();
        let daemon = connect.join().unwrap().unwrap();
        let edited = DaemonSettings {
            computer_use_enabled: true,
            ..baseline.clone()
        };
        daemon.update_settings(edited.clone()).unwrap();
        let first = read(&mut ws);
        assert_eq!(first["command"]["settings"], json!(edited));
        daemon.update_settings(baseline.clone()).unwrap();
        assert!(daemon.has_pending_settings());
        assert_eq!(first["command"]["type"], "patchSettings");
        assert_eq!(first["command"]["base"], json!(baseline));
        ws.send(reply(&first, json!({"type":"settings","settings":edited})))
            .unwrap();
        let last = read(&mut ws);
        assert_eq!(last["command"]["settings"], json!(baseline));

        // The final request is on the wire, still unacknowledged. A timeout
        // can release the quit hook but must not dispatch a second write.
        let error = smol::block_on(daemon.flush_settings_on_quit()).unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::TimedOut
        );
        assert!(daemon.has_pending_settings());
        let done = daemon.flush_settings_on_quit();
        assert_eq!(last["command"]["base"], json!(edited));
        ws.send(reply(&last, json!({"type":"settings","settings":baseline})))
            .unwrap();
        smol::block_on(done).unwrap();
        assert!(!daemon.has_pending_settings());
        assert_eq!(daemon.settings(), baseline);

        // GPUI drops the window after collecting quit futures. Even if
        // the first ACK arrives afterwards the final value must still send.
        daemon.update_settings(edited.clone()).unwrap();
        let first = read(&mut ws);
        assert_eq!(first["command"]["settings"], json!(edited));
        daemon.update_settings(baseline.clone()).unwrap();
        let done = daemon.flush_settings_on_quit();
        drop(daemon);
        assert_eq!(first["command"]["type"], "patchSettings");
        assert_eq!(first["command"]["base"], json!(baseline));
        ws.send(reply(&first, json!({"type":"settings","settings":edited})))
            .unwrap();
        let last = read(&mut ws);
        assert_eq!(last["command"]["settings"], json!(baseline));
        assert_eq!(last["command"]["base"], json!(edited));
        ws.send(reply(&last, json!({"type":"settings","settings":baseline})))
            .unwrap();
        smol::block_on(done).unwrap();
    }

    #[test]
    fn business_and_management_must_describe_the_same_instance_and_worker() {
        let mut info = DaemonClient::offline().daemon_info().clone();
        let id = Uuid::new_v4();
        info.epoch = Some(Uuid::new_v4());
        let mut status = management::Status::from_daemon(Some(info.clone()));
        status.instance_id = Some(id);
        // Older managed v9 instances authenticate only through the epoch.
        assert_eq!(matching_instance(&info, &status), Ok(id));
        info.instance_id = Some(Uuid::new_v4());
        assert_eq!(
            matching_instance(&info, &status),
            Err(ProbeError::InstanceMismatch)
        );
        info.instance_id = Some(id);
        assert_eq!(matching_instance(&info, &status), Ok(id));
        status.epoch = Some(Uuid::new_v4());
        assert_eq!(
            matching_instance(&info, &status),
            Err(ProbeError::Connection)
        );
        info.epoch = None;
        status.epoch = None;
        assert_eq!(
            matching_instance(&info, &status),
            Err(ProbeError::Connection)
        );
    }

    #[test]
    fn remote_reconnect_backoff_is_jittered_and_capped() {
        assert_eq!(remote_backoff(0, 0), Duration::from_millis(500));
        assert!(remote_backoff(2, 100) > remote_backoff(2, 0));
        assert_eq!(remote_backoff(u32::MAX, 255), Duration::from_secs(30));
    }

    #[test]
    fn browser_origins_are_exact_and_deduplicated() {
        assert_eq!(
            parse_allowed_origins(
                "https://app.launcher.test, http://localhost:3001, https://app.launcher.test"
            )
            .unwrap(),
            ["https://app.launcher.test", "http://localhost:3001"]
        );
        assert!(parse_allowed_origins("https://app.launcher.test/path").is_err());
        assert!(parse_allowed_origins("ws://app.launcher.test").is_err());
    }

    #[test]
    fn desktop_uses_loopback_to_reach_an_unspecified_listener() {
        assert_eq!(
            desktop_client_address("0.0.0.0:34123").unwrap().to_string(),
            "127.0.0.1:34123"
        );
        assert_eq!(
            desktop_client_address("[::]:34123").unwrap().to_string(),
            "[::1]:34123"
        );
    }
}
