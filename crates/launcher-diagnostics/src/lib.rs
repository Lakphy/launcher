//! Best-effort, process-local diagnostics. Producers can only submit bounded
//! metadata. One independent worker owns the filesystem and periodic sampling.
mod storage;

use crossbeam_channel::{Receiver, Sender, bounded};
use serde::Serialize;
use std::fmt::{self, Write as _};
use std::io::Write as _;
use std::panic::Location;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const PERIOD: Duration = Duration::from_secs(30);
static QUEUE: OnceLock<Sender<Message>> = OnceLock::new();
static DROPPED: AtomicU64 = AtomicU64::new(0);
static ACTIVE_RENDERS: AtomicU64 = AtomicU64::new(0);
static INACTIVE_RENDERS: AtomicU64 = AtomicU64::new(0);
static PULSE_WAKES: AtomicU64 = AtomicU64::new(0);
static DRAINS: AtomicU64 = AtomicU64::new(0);
static MAX_DRAIN_US: AtomicU64 = AtomicU64::new(0);
static MAX_PENDING: AtomicU64 = AtomicU64::new(0);
static REQUESTS: AtomicU64 = AtomicU64::new(0);
static DESKTOP_TICKS: AtomicU64 = AtomicU64::new(0);
static MAX_TICK_GAP_MS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
enum Level {
    Info,
    Warn,
    Error,
}

#[derive(Serialize)]
pub struct Event {
    name: &'static str,
    level: Level,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_error: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    io_kind: Option<String>,
    #[serde(skip)]
    hint: Option<String>,
    #[serde(skip)]
    classification_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_excerpt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sqlite_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cap: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recursive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetch_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetch_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cli_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handler_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resident_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<String>,
}

impl Event {
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            level: Level::Info,
            operation: None,
            provider: None,
            cause: None,
            os_error: None,
            http_status: None,
            child_pid: None,
            exit_code: None,
            io_kind: None,
            hint: None,
            classification_only: false,
            error_excerpt: None,
            sqlite_code: None,
            turn: None,
            output_bytes: None,
            session: None,
            runtime: None,
            request: None,
            connection: None,
            elapsed_ms: None,
            turn_count: None,
            count: None,
            cap: None,
            recursive: None,
            fetch_id: None,
            source: None,
            fetch_ms: None,
            wait_ms: None,
            retry_ms: None,
            stage_ms: None,
            cli_version: None,
            handler_ms: None,
            resident_bytes: None,
            line: None,
            file: None,
        }
    }

    pub fn scoped(name: &'static str, session: Uuid, runtime: Uuid) -> Self {
        let mut event = Self::new(name);
        event.session = (!session.is_nil()).then_some(session);
        event.runtime = (!runtime.is_nil()).then_some(runtime);
        event
    }

    /// Never record raw subprocess output, build tags or arbitrary suffixes.
    pub fn set_cli_version(&mut self, version: Option<&str>) {
        self.cli_version = version.and_then(|text| {
            let core = text.split(['-', '+']).next()?;
            (core.len() <= 32
                && core.contains('.')
                && core
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())))
            .then(|| core.to_owned())
        });
    }

    pub fn describe(&mut self, text: &str) {
        self.hint = Some(text[..text.floor_char_boundary(text.len().min(768))].to_owned());
    }

    /// For untrusted messages (e.g. remote RPC replies), never include the
    /// original wording, even in the local error detail mode.
    pub fn classify_only(&mut self, text: &str) {
        self.classification_only = true;
        self.describe(text);
    }

    pub fn classify_error_only(&mut self, error: &(dyn std::error::Error + 'static)) {
        self.classification_only = true;
        self.describe_error(error);
    }

    pub fn describe_error(&mut self, error: &(dyn std::error::Error + 'static)) {
        use std::io::ErrorKind::*;
        if let Some(io) = error.downcast_ref::<std::io::Error>() {
            self.os_error = io.raw_os_error();
            self.io_kind = Some(format!("{:?}", io.kind()));
            self.cause = self.cause.or(match io.kind() {
                TimedOut => Some("timeout"),
                UnexpectedEof => Some("unexpected_eof"),
                NotFound => Some("not_found"),
                PermissionDenied => Some("permission_denied"),
                ConnectionRefused => Some("connection_refused"),
                ConnectionReset => Some("connection_reset"),
                ConnectionAborted | NotConnected => Some("disconnected"),
                AddrInUse => Some("address_in_use"),
                NetworkUnreachable | HostUnreachable => Some("network_unreachable"),
                BrokenPipe => Some("broken_pipe"),
                StorageFull => Some("disk_full"),
                ReadOnlyFilesystem => Some("read_only"),
                OutOfMemory => Some("out_of_memory"),
                InvalidData => Some("invalid_data"),
                _ => None,
            });
        } else if error.is::<serde_json::Error>() {
            self.cause.get_or_insert("invalid_json");
        }
        self.hint = Some(error_prefix(error));
    }

    fn classify(&mut self, include_excerpt: bool) {
        if let Some(hint) = self.hint.take() {
            self.cause.get_or_insert_with(|| cause(&hint));
            if include_excerpt && !self.classification_only && !looks_sensitive(&hint) {
                self.error_excerpt = Some(hint);
            }
        }
    }

    /// Call only on a background thread at a large allocation boundary.
    pub fn sample_memory(&mut self) {
        #[cfg(target_os = "macos")]
        {
            self.resident_bytes = resident_bytes();
        }
    }

    pub fn emit(self) {
        if let Some(queue) = QUEUE.get() {
            let _ = submit(queue, Message::Event(now_ms(), self), &DROPPED);
        }
    }

    #[track_caller]
    pub fn warn(mut self) {
        self.at(Level::Warn, Location::caller());
        self.emit();
    }

    #[track_caller]
    pub fn error(mut self) {
        self.at(Level::Error, Location::caller());
        self.emit();
    }

    fn at(&mut self, level: Level, location: &Location<'_>) {
        self.level = level;
        self.line = Some(location.line());
        self.file = location
            .file()
            .rsplit(['/', '\\'])
            .next()
            .map(str::to_owned);
    }
}

// The explicit detail mode is for local reproduction. Suppress whole excerpts
// with common credential markers rather than guessing where a secret ends.
fn looks_sensitive(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "authorization",
        "bearer ",
        "token",
        "password",
        "secret",
        "api_key",
        "api-key",
        "apikey",
        "cookie",
        "private key",
        "sk-",
        "ghp_",
        "github_pat_",
        "credential",
        "sessionid",
        "signature=",
        "x-auth",
        "access_key",
        "data:image/",
        "://",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

// Provider errors can contain prompts, credentials, filenames and whole
// command lines. Match a bounded prefix and only export known categories.
fn cause(message: &str) -> &'static str {
    let prefix =
        message[..message.floor_char_boundary(768.min(message.len()))].to_ascii_lowercase();
    for (needle, category) in [
        (
            "workspace routing discovery failed",
            "workspace_routing_discovery_failed",
        ),
        ("permission denied", "permission_denied"),
        ("operation not permitted", "permission_denied"),
        ("no access token", "credentials_missing"),
        ("credentials missing", "credentials_missing"),
        ("not logged in", "authentication"),
        ("sign in required", "authentication"),
        ("unauthorized", "authentication"),
        ("authentication", "authentication"),
        ("401 unauthorized", "authentication"),
        ("http 401", "authentication"),
        ("403 forbidden", "forbidden"),
        ("http 403", "forbidden"),
        ("429 too many", "rate_limited"),
        ("http 429", "rate_limited"),
        ("http 502", "bad_gateway"),
        ("http 503", "service_unavailable"),
        ("http 504", "gateway_timeout"),
        ("http 5", "server_error"),
        ("http 4", "client_error"),
        ("too many requests", "rate_limited"),
        ("rate limit", "rate_limited"),
        ("timed out", "timeout"),
        ("timeout", "timeout"),
        ("deadline exceeded", "timeout"),
        ("context window", "context_limit"),
        ("context length", "context_limit"),
        ("too many tokens", "context_limit"),
        ("overloaded", "overloaded"),
        ("queue full", "queue_full"),
        ("queue is full", "queue_full"),
        ("no numerical quota", "missing_values"),
        ("quota", "quota"),
        ("no space", "disk_full"),
        ("database or disk is full", "disk_full"),
        ("database is locked", "database_busy"),
        ("database is busy", "database_busy"),
        ("another launcher daemon owns", "database_busy"),
        ("file is not a database", "invalid_database"),
        ("non-contiguous migration", "migration_history"),
        ("disk i/o error", "disk_io"),
        ("unable to open database", "database_open"),
        ("database disk image is malformed", "database_corrupt"),
        ("read-only", "read_only"),
        ("readonly database", "read_only"),
        ("too many open files", "file_limit"),
        ("out of memory", "out_of_memory"),
        ("not installed", "not_installed"),
        ("not found", "not_found"),
        ("no such file", "not_found"),
        ("connection refused", "connection_refused"),
        ("connection reset", "connection_reset"),
        ("connectionfailed", "connection_failed"),
        ("unknownoperation", "unknown_operation"),
        ("needsrecovery", "needs_recovery"),
        ("insufficientspace", "disk_full"),
        ("staleplan", "stale_plan"),
        ("updatesourceunavailable", "update_source_unavailable"),
        ("broken pipe", "broken_pipe"),
        ("address already in use", "address_in_use"),
        ("network is unreachable", "network_unreachable"),
        ("could not resolve host", "dns"),
        ("failed to lookup address", "dns"),
        ("dns error", "dns"),
        ("certificate", "certificate"),
        ("tls", "tls"),
        ("unexpected eof", "unexpected_eof"),
        ("transport write failed", "transport_write"),
        ("protocol mismatch", "protocol_mismatch"),
        ("invalid json", "invalid_json"),
        ("disconnected", "disconnected"),
        ("closed", "closed"),
        ("invalid", "invalid_data"),
        ("unsupported", "unsupported"),
        ("cancel", "cancelled"),
        ("exited", "process_exit"),
    ] {
        if prefix.contains(needle) {
            return category;
        }
    }
    "unclassified"
}

/// Formatting may encounter an error containing an entire rejected prompt.
/// Stop the formatter at the same byte limit as the classifier.
fn error_prefix(error: &dyn std::error::Error) -> String {
    struct Prefix(String);
    impl fmt::Write for Prefix {
        fn write_str(&mut self, part: &str) -> fmt::Result {
            let bytes = part.len().min(768 - self.0.len());
            self.0.push_str(&part[..part.floor_char_boundary(bytes)]);
            if bytes < part.len() {
                Err(fmt::Error)
            } else {
                Ok(())
            }
        }
    }
    let mut prefix = Prefix(String::new());
    let _ = write!(prefix, "{error}");
    prefix.0
}

#[track_caller]
pub fn failed(name: &'static str, error: &(dyn std::error::Error + 'static)) {
    let mut event = Event::new(name);
    event.describe_error(error);
    event.error();
}

#[track_caller]
pub fn failure(name: &'static str, message: &str) {
    let mut event = Event::new(name);
    event.describe(message);
    event.error();
}

pub fn rendered(active: bool) {
    if active {
        ACTIVE_RENDERS.fetch_add(1, Relaxed);
    } else {
        INACTIVE_RENDERS.fetch_add(1, Relaxed);
    }
}

/// A clock tick notifying one or more views, counted once even when panes
/// share a frame. This counts redraw requests, not actual presentations.
pub fn pulse_wake() {
    PULSE_WAKES.fetch_add(1, Relaxed);
}

/// Piggyback on the desktop's existing one-second maintenance timer. Even
/// when the event loop stops making progress, the writer can sample zero.
pub fn desktop_tick(gap: Duration) {
    DESKTOP_TICKS.fetch_add(1, Relaxed);
    MAX_TICK_GAP_MS.fetch_max(gap.as_millis() as u64, Relaxed);
}

pub fn drained(elapsed: Duration) {
    DRAINS.fetch_add(1, Relaxed);
    MAX_DRAIN_US.fetch_max(elapsed.as_micros() as u64, Relaxed);
}

pub fn pending(count: usize) {
    MAX_PENDING.fetch_max(count as u64, Relaxed);
}
pub fn request_handled() {
    REQUESTS.fetch_add(1, Relaxed);
}

enum Message {
    Event(u64, Event),
    Flush { done: Sender<()>, stop: bool },
}

fn submit(queue: &Sender<Message>, msg: Message, dropped: &AtomicU64) -> bool {
    if queue.try_send(msg).is_err() {
        dropped.fetch_add(1, Relaxed);
        return false;
    }
    true
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn start(role: &'static str, version: &'static str) {
    start_in(role, version, None)
}

/// Instance-scoped daemons must never share retention or diagnostics with
/// the desktop. Resolve the default directory on the writer thread as before.
pub fn start_in(role: &'static str, version: &'static str, logs: Option<std::path::PathBuf>) {
    let (tx, rx) = bounded(512);
    if QUEUE.set(tx).is_err() {
        return;
    }
    let started = now_ms();
    if let Err(error) = std::thread::Builder::new()
        .name("launcher-diagnostics".into())
        .spawn(move || run(role, version, logs, started, rx))
    {
        let _ = writeln!(
            std::io::stderr(),
            "Launcher diagnostics unavailable ({:?})",
            error.kind()
        );
        return;
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let mut event = Event::new("process.panic");
        event.level = Level::Error;
        if let Some(location) = info.location() {
            event.at(Level::Error, location);
        }
        event.emit();
        previous(info);
    }));
}

/// Bound the last drain after the event loop has returned. Never called by a
/// request, renderer, panic hook or provider worker.
pub fn finish() {
    drain(true);
}

/// Best-effort barrier before replacing the process image. Shares a single
/// time budget for queue admission and the writer acknowledgement.
pub fn flush() {
    drain(false);
}

fn drain(stop: bool) {
    let deadline = Instant::now() + Duration::from_millis(100);
    let (tx, rx) = bounded(1);
    if let Some(queue) = QUEUE.get()
        && queue
            .send_deadline(Message::Flush { done: tx, stop }, deadline)
            .is_ok()
    {
        let _ = rx.recv_deadline(deadline);
    }
}

#[derive(Serialize)]
struct Record<'a, T> {
    timestamp_ms: u64,
    sequence: u64,
    #[serde(flatten)]
    process: &'a Process,
    #[serde(flatten)]
    event: &'a T,
}

#[derive(Serialize)]
struct Process {
    process: &'static str,
    pid: u32,
    run_id: Uuid,
    version: &'static str,
}

struct Writer {
    process: Process,
    files: storage::Files,
    sequence: u64,
    reported_loss: (u64, u64),
}

impl Writer {
    fn record(&mut self, timestamp_ms: u64, event: &impl Serialize) -> bool {
        self.sequence += 1;
        self.files.write(&Record {
            timestamp_ms,
            sequence: self.sequence,
            process: &self.process,
            event,
        })
    }

    // A short-lived process may never reach the next performance sample.
    // Report the gap on the first successful write after storage recovers.
    fn report_loss(&mut self, dropped: u64) {
        let loss = (dropped, self.files.lost);
        if self.reported_loss == loss {
            return;
        }
        let mut event = serde_json::json!({
            "name": "diagnostics.loss", "level": Level::Warn,
            "dropped_queue": dropped, "dropped_writer": self.files.lost,
        });
        if let Some(kind) = self.files.last_error {
            event["io_kind"] = format!("{kind:?}").into();
        }
        if self.record(now_ms(), &event) {
            self.reported_loss = loss;
            self.files.last_error = None;
        }
    }
}

#[derive(Serialize)]
struct Sample {
    name: &'static str,
    level: Level,
    window_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    desktop_ticks: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tick_gap_ms: Option<u64>,
    renders: u64,
    inactive_renders: u64,
    pulse_wakes: u64,
    pump_drains: u64,
    max_drain_us: u64,
    max_pending_events: u64,
    rpc_requests: u64,
    dropped_queue: u64,
    dropped_writer: u64,
    #[cfg(unix)]
    process_resources: Option<Resources>,
}

#[cfg(unix)]
#[derive(Serialize)]
struct Resources {
    cpu_total_ms: u64,
    peak_rss_bytes: u64,
    #[cfg(target_os = "macos")]
    resident_bytes: Option<u64>,
}

#[cfg(unix)]
fn resources() -> Option<Resources> {
    let mut usage = std::mem::MaybeUninit::uninit();
    // getrusage initializes the supplied buffer on success.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return None;
    }
    let usage = unsafe { usage.assume_init() };
    let ms = |v: libc::timeval| v.tv_sec as u64 * 1000 + v.tv_usec as u64 / 1000;
    let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
    Some(Resources {
        cpu_total_ms: ms(usage.ru_utime) + ms(usage.ru_stime),
        peak_rss_bytes: usage.ru_maxrss as u64 * unit,
        #[cfg(target_os = "macos")]
        resident_bytes: resident_bytes(),
    })
}

#[cfg(target_os = "macos")]
fn resident_bytes() -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // PROC_PIDTASKINFO writes this structure. A partial response or failed
    // sample must not expose uninitialized fields.
    let bytes = unsafe {
        libc::proc_pidinfo(
            std::process::id() as libc::pid_t,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if bytes == size {
        Some(unsafe { info.assume_init() }.pti_resident_size)
    } else {
        None
    }
}

fn run(
    role: &'static str,
    version: &'static str,
    logs: Option<std::path::PathBuf>,
    started: u64,
    rx: Receiver<Message>,
) {
    let Some(dir) = logs.or_else(storage::directory) else {
        let _ = writeln!(
            std::io::stderr(),
            "Launcher diagnostics directory unavailable"
        );
        return;
    };
    let mut writer = Writer {
        process: Process {
            process: role,
            pid: std::process::id(),
            run_id: Uuid::new_v4(),
            version,
        },
        files: storage::Files::new(dir.join(role)),
        sequence: 0,
        reported_loss: (0, 0),
    };
    let include_excerpt =
        std::env::var_os("LAUNCHER_LOG_ERROR_DETAILS").is_some_and(|value| value == "1");
    writer.record(
        started,
        &serde_json::json!({
            "name": "process.start", "level": Level::Info,
            "os": std::env::consts::OS, "arch": std::env::consts::ARCH,
            "debug": cfg!(debug_assertions), "error_details": include_excerpt,
        }),
    );
    let mut last = Instant::now();
    loop {
        match rx.recv_deadline(last + PERIOD) {
            Ok(Message::Event(timestamp_ms, mut event)) => {
                event.classify(include_excerpt);
                if writer.record(timestamp_ms, &event) && writer.files.last_error.is_some() {
                    writer.report_loss(DROPPED.load(Relaxed));
                }
            }
            Ok(Message::Flush { done, stop }) => {
                writer.report_loss(DROPPED.load(Relaxed));
                if stop {
                    writer.record(now_ms(), &Event::new("process.stop"));
                    // Release the segment lock before acknowledging shutdown.
                    // Windows blocks reads through other handles while it is held.
                    drop(writer);
                    let _ = done.try_send(());
                    return;
                }
                let _ = done.try_send(());
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
        }
        if last.elapsed() >= PERIOD {
            let inactive_renders = INACTIVE_RENDERS.swap(0, Relaxed);
            let desktop_ticks = (role == "desktop").then(|| DESKTOP_TICKS.swap(0, Relaxed));
            let max_tick_gap_ms = (role == "desktop").then(|| MAX_TICK_GAP_MS.swap(0, Relaxed));
            let sample = Sample {
                name: "performance.window",
                level: if desktop_ticks == Some(0) || max_tick_gap_ms.is_some_and(|gap| gap >= 5000)
                {
                    Level::Warn
                } else {
                    Level::Info
                },
                desktop_ticks,
                max_tick_gap_ms,
                window_ms: last.elapsed().as_millis() as u64,
                renders: ACTIVE_RENDERS.swap(0, Relaxed) + inactive_renders,
                inactive_renders,
                pulse_wakes: PULSE_WAKES.swap(0, Relaxed),
                pump_drains: DRAINS.swap(0, Relaxed),
                max_drain_us: MAX_DRAIN_US.swap(0, Relaxed),
                max_pending_events: MAX_PENDING.swap(0, Relaxed),
                rpc_requests: REQUESTS.swap(0, Relaxed),
                dropped_queue: DROPPED.load(Relaxed),
                dropped_writer: writer.files.lost,
                #[cfg(unix)]
                process_resources: resources(),
            };
            last = Instant::now();
            if writer.record(now_ms(), &sample) {
                writer.report_loss(sample.dropped_queue);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn records(dir: &std::path::Path) -> Vec<serde_json::Value> {
        let file = fs::read_dir(dir).unwrap().next().unwrap().unwrap().path();
        fs::read_to_string(file)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn writer_orders_events_and_flushes_without_disclosing_remote_data() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let logs = dir.clone();
        let (tx, rx) = bounded(4);
        let worker = std::thread::spawn(move || run("test", "v1", Some(logs), 100, rx));
        let connection = Uuid::new_v4();
        let mut event = Event::new("rpc.failed");
        event.connection = Some(connection);
        event.classify_only("context window exceeded for private input");
        event.at(Level::Error, Location::caller());
        tx.send(Message::Event(101, event)).unwrap();
        let flush = |stop| {
            let (done, ack) = bounded(1);
            tx.send(Message::Flush { done, stop }).unwrap();
            ack.recv_timeout(Duration::from_secs(2)).unwrap();
        };
        flush(false);
        // The active segment is exclusively locked, so Windows can inspect
        // its length but cannot read the records through another handle.
        let path = fs::read_dir(dir.join("test"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let flushed = fs::metadata(&path).unwrap().len();
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert!(matches!(
            file.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        flush(true);
        file.try_lock()
            .expect("stop must release the segment before acknowledging");
        drop(file);
        let text = fs::read_to_string(&path).unwrap();
        let (prefix, tail) = text.split_at(flushed as usize);
        assert_eq!(prefix.lines().count(), 2);
        assert_eq!(tail.lines().count(), 1);
        let rows: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows[0]["name"], "process.start");
        assert_eq!(rows[0]["run_id"], rows[1]["run_id"]);
        assert_eq!(rows[1]["sequence"], 2);
        assert_eq!(rows[1]["file"], "lib.rs");
        assert_eq!(rows[1]["level"], "error");
        assert_eq!(rows[1]["connection"], connection.to_string());
        assert_eq!(rows[1]["cause"], "context_limit");
        assert!(!rows[1].to_string().contains("private input"));
        assert_eq!(rows[2]["name"], "process.stop");
        drop(tx);
        worker.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn loss_warning_reports_changes_only() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let mut writer = Writer {
            process: Process {
                process: "test",
                pid: 1,
                run_id: Uuid::new_v4(),
                version: "v1",
            },
            files: storage::Files::new(dir.clone()),
            sequence: 0,
            reported_loss: (0, 0),
        };
        writer.report_loss(0);
        writer.files.lost = 2;
        writer.files.last_error = Some(std::io::ErrorKind::PermissionDenied);
        writer.report_loss(3);
        writer.report_loss(3);
        writer.report_loss(5);
        drop(writer);
        let rows = records(&dir);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["name"], "diagnostics.loss");
        assert_eq!(rows[0]["dropped_writer"], 2);
        assert_eq!(rows[0]["io_kind"], "PermissionDenied");
        assert_eq!(rows[1]["dropped_queue"], 5);
        assert!(rows[1].get("io_kind").is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn typed_causes_ignore_language_and_never_export_classification_only_hints() {
        let mut event = Event::new("rpc.failed");
        event.classify_error_only(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "不能访问 private file",
        ));
        event.classify(true);
        assert_eq!(event.cause, Some("permission_denied"));
        assert!(event.error_excerpt.is_none());
        let mut event = Event::new("rpc.failed");
        event.classify_only("could not resolve host private.example");
        event.classify(true);
        assert_eq!(event.cause, Some("dns"));
        assert!(event.error_excerpt.is_none());
    }

    #[test]
    fn client_versions_never_record_freeform_install_output() {
        let mut event = Event::new("provider.update_finished");
        event.set_cli_version(Some("1.2.3-private-build"));
        assert_eq!(event.cli_version.as_deref(), Some("1.2.3"));
        for invalid in ["1.3:private", "3.4/username", "5..2", "1.2 secret"] {
            event.set_cli_version(Some(invalid));
            assert!(event.cli_version.is_none());
        }
    }

    #[test]
    fn saturation_drops_without_a_reader() {
        let (tx, _rx) = bounded(1);
        let dropped = AtomicU64::new(0);
        assert!(submit(
            &tx,
            Message::Event(0, Event::new("first")),
            &dropped
        ));
        assert!(!submit(
            &tx,
            Message::Event(0, Event::new("second")),
            &dropped
        ));
        assert_eq!(dropped.load(Relaxed), 1);
    }

    #[test]
    fn diagnostic_excerpt_requires_opt_in_and_skips_credentials() {
        let mut event = Event::new("provider.error");
        event.describe("remote service rejected the request");
        event.classify(true);
        assert_eq!(
            event.error_excerpt.as_deref(),
            Some("remote service rejected the request")
        );

        let mut event = Event::new("provider.error");
        event.describe("Authorization: Bearer private-value");
        event.classify(true);
        assert!(
            !serde_json::to_string(&event)
                .unwrap()
                .contains("private-value")
        );
        assert!(event.error_excerpt.is_none());
    }

    #[test]
    fn freeform_messages_never_enter_records() {
        let mut event = Event::new("provider.error");
        event.describe("permission denied reading /private/secret");
        assert!(!serde_json::to_string(&event).unwrap().contains("secret"));
        event.classify(false);
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("permission_denied"));
        assert!(!json.contains("secret"));
        assert_eq!(
            cause("workspace routing discovery failed: timeout"),
            "workspace_routing_discovery_failed"
        );
        assert_eq!(cause(&"私".repeat(400)), "unclassified");
        assert_eq!(cause("file is not a database"), "invalid_database");
        assert_eq!(
            cause("another Launcher daemon owns this task database"),
            "database_busy"
        );
    }
}
