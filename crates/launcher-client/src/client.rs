use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use parking_lot::Mutex;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};
use uuid::Uuid;

use launcher_diagnostics::Event as Diagnostic;
use launcher_protocol::MAX_WIRE_MESSAGE_BYTES;
use launcher_protocol::model::ProviderKind;
use launcher_protocol::{
    ClientMessage, Command, DaemonInfo, PROTOCOL_VERSION, ReplayCursor, Request, ResponseOutcome,
    ResponsePayload, SequencedEvent, ServerMessage,
};

use launcher_transport::{Connection, Event};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
// Commit-message generation allows up to 90 s for the Git snapshot and
// 180 s for the provider. A client update needs room for the background
// queue, shell discovery, a 95 s installer and a final 8 s version probe.
fn request_timeout(command: &Command) -> Duration {
    match command {
        Command::UpdateProviderClient { .. }
        | Command::Workspace {
            operation: launcher_protocol::WorkspaceOperation::GenerateCommitMessage { .. },
        } => Duration::from_secs(300),
        _ => REQUEST_TIMEOUT,
    }
}

const MAX_BUFFERED_EVENTS_PER_RUNTIME: usize = 4096;
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const MAX_CHUNK_BYTES: usize = 128 * 1024;

/// The request was enqueued, but no trustworthy response was received.
/// A mutation may already have been committed on the daemon.
#[derive(Debug)]
pub(crate) struct MissingReply(pub(crate) String);

impl std::fmt::Display for MissingReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MissingReply {}

/// Explicit error response. Distinct from a dropped reply or timeout, where
/// the command may still have been accepted by the daemon.
#[derive(Debug)]
struct RejectedReply(String);

impl std::fmt::Display for RejectedReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RejectedReply {}

// Copy only the identifiers needed after the command moves into the socket
// queue. Never retain a request, serialize it again, or log a remote message.
struct RpcTrace {
    started: Instant,
    connection: Option<Uuid>,
    request: Uuid,
    session: Uuid,
    runtime: Uuid,
    turn: Option<Uuid>,
    operation: &'static str,
    trace_success: bool,
}

impl RpcTrace {
    fn new(
        client: &DaemonClient,
        request: Uuid,
        session: Uuid,
        runtime: Uuid,
        command: &Command,
    ) -> Self {
        let trace = Self {
            started: Instant::now(),
            connection: client.inner.connection,
            request,
            session: command.diagnostic_session(session),
            runtime,
            turn: command.turn_id(),
            operation: command.operation_name(),
            trace_success: command.trace_rpc_success(),
        };
        if trace.trace_success && !request.is_nil() {
            trace.event("rpc.client_started").emit();
        }
        trace
    }

    fn event(&self, name: &'static str) -> Diagnostic {
        let mut event = Diagnostic::scoped(name, self.session, self.runtime);
        event.connection = self.connection;
        event.request = (!self.request.is_nil()).then_some(self.request);
        event.turn = self.turn;
        event.operation = Some(self.operation);
        event.elapsed_ms = Some(self.started.elapsed().as_millis() as u64);
        event
    }

    #[track_caller]
    fn failed(&self, name: &'static str, cause: &'static str) {
        let mut event = self.event(name);
        event.cause = Some(cause);
        event.error();
    }

    #[track_caller]
    fn send_failed(&self, full: bool) {
        self.failed(
            "rpc.enqueue_failed",
            if full { "queue_full" } else { "closed" },
        );
    }

    #[track_caller]
    fn replied(&self, result: &anyhow::Result<ResponsePayload>) {
        match result {
            Err(error) => {
                let mut event = self.event(if error.is::<MissingReply>() {
                    "rpc.wait_failed"
                } else {
                    "rpc.client_failed"
                });
                event.classify_error_only(error.root_cause());
                event.error();
            }
            Ok(payload) => {
                let elapsed = self.started.elapsed();
                if let Some(cause) = payload.diagnostic_failure() {
                    self.failed("rpc.client_failed", cause);
                } else if elapsed >= Duration::from_millis(250) {
                    let event = self.event("rpc.client_slow");
                    if elapsed >= Duration::from_secs(2) {
                        event.warn();
                    } else {
                        event.emit();
                    }
                } else if self.trace_success {
                    self.event("rpc.client_completed").emit();
                }
            }
        }
    }
}

// Fragments live and expire with the outstanding request. No cross-connection
// cache and no allocations for unknown, cancelled or timed-out request IDs.
enum ReplySink {
    Request(Sender<anyhow::Result<ResponsePayload>>),
    Control(smol::channel::Sender<anyhow::Result<ResponsePayload>>),
}

impl ReplySink {
    fn send(self, result: anyhow::Result<ResponsePayload>) {
        match self {
            Self::Request(tx) => {
                let _ = tx.try_send(result);
            }
            Self::Control(tx) => {
                let _ = tx.try_send(result);
            }
        }
    }
}

type UpdateProgress = smol::channel::Sender<(Uuid, launcher_protocol::ProviderUpdateStage)>;

struct PendingResponse {
    progress: Option<UpdateProgress>,
    sender: ReplySink,
    parts: Vec<String>,
    bytes: usize,
}

fn finish_response(pending: PendingResponse, outcome: Option<ResponseOutcome>) {
    let result = match outcome {
        Some(ResponseOutcome::Ok { payload }) => Ok(payload),
        Some(ResponseOutcome::Error { error }) => Err(RejectedReply(error.message).into()),
        None => Err(MissingReply("invalid launcher-daemon response chunks".into()).into()),
    };
    pending.sender.send(result);
}

fn receive_chunk(inner: &ClientInner, id: Uuid, index: u32, last: bool, data: String) {
    let mut requests = inner.pending.lock();
    if !requests.contains_key(&id) {
        return;
    }
    // Limit all simultaneous incomplete replies as well as each individual
    // message. The normal case interleaves many small, unchunked replies.
    let total = requests.values().map(|req| req.bytes).sum::<usize>();
    let req = requests.get_mut(&id).unwrap();
    let valid = !data.is_empty()
        && data.len() <= MAX_CHUNK_BYTES
        && index as usize == req.parts.len()
        && index < 1024
        && req.bytes + data.len() <= MAX_RESPONSE_BYTES
        && total + data.len() <= 2 * MAX_RESPONSE_BYTES;
    if valid {
        req.bytes += data.len();
        req.parts.push(data);
        if !last {
            return;
        }
    }
    let mut pending = requests.remove(&id).unwrap();
    drop(requests);
    let outcome = if valid {
        let body = std::mem::take(&mut pending.parts).concat();
        match serde_json::from_str::<ServerMessage>(&body) {
            Ok(ServerMessage::Response {
                request_id,
                outcome,
            }) if request_id == id => Some(outcome),
            _ => None,
        }
    } else {
        None
    };
    finish_response(pending, outcome);
}

// None means the bounded reader overflowed. Keep ownership until its
// worker has stopped so a late detach cannot race a replacement tab.
type TerminalRoutes = HashMap<(Uuid, Uuid), Option<Sender<SequencedEvent>>>;

pub struct TerminalSubscription {
    inner: Arc<ClientInner>,
    key: (Uuid, Uuid),
    events: Receiver<SequencedEvent>,
}

impl TerminalSubscription {
    pub fn events(&self) -> &Receiver<SequencedEvent> {
        &self.events
    }
}

impl Drop for TerminalSubscription {
    fn drop(&mut self) {
        self.inner.terminals.lock().remove(&self.key);
    }
}

/// A preparation and an already installed view can attach to the same
/// generation on one socket. Dropping either must not close its sibling.
#[derive(Default)]
struct RuntimeListeners(Vec<(Uuid, Sender<SequencedEvent>)>);

impl RuntimeListeners {
    fn deliver(&self, event: SequencedEvent) -> Result<(), SequencedEvent> {
        let Some(((_, last), rest)) = self.0.split_last() else {
            return Err(event);
        };
        // The ordinary single-view path transfers ownership without cloning.
        let mut sent = false;
        for (_, listener) in rest {
            sent |= listener.send(event.clone()).is_ok();
        }
        match last.send(event) {
            Err(error) if !sent => Err(error.0),
            _ => Ok(()),
        }
    }
}

pub struct RuntimeSubscription {
    inner: Arc<ClientInner>,
    key: (Uuid, Uuid),
    id: Uuid,
    events: Receiver<SequencedEvent>,
}

impl RuntimeSubscription {
    pub fn events(&self) -> &Receiver<SequencedEvent> {
        &self.events
    }
}

impl Drop for RuntimeSubscription {
    fn drop(&mut self) {
        self.inner.remove_listener(self.key, self.id);
    }
}

struct ClientInner {
    connection: Option<Uuid>,
    info: DaemonInfo,
    transfers: Transfers,
    pending: Mutex<HashMap<Uuid, PendingResponse>>,
    sessions: Mutex<HashMap<(Uuid, Uuid), RuntimeListeners>>,
    terminals: Mutex<TerminalRoutes>,
    pending_events: Mutex<HashMap<(Uuid, Uuid), VecDeque<SequencedEvent>>>,
    task_state_subscribers: Mutex<Vec<Sender<u64>>>,
    settings_subscribers: Mutex<Vec<Sender<u64>>>,
    provider_config_subscribers: Mutex<Vec<Sender<ProviderKind>>>,
    quota_subscribers: Mutex<Vec<Sender<ProviderKind>>>,
    last_sequences: Mutex<HashMap<(Uuid, Uuid), LastSequence>>,
    disconnected: AtomicBool,
    disconnect_wakers: Mutex<Vec<std::thread::Thread>>,
    // The low bit records access. A revocation also retires outstanding
    // authorization replies which may have been delayed on a worker.
    computer_access: AtomicUsize,
    resync: Mutex<HashSet<Uuid>>,
    awaiting_snapshot: Mutex<HashSet<Uuid>>,
    active_turns: Mutex<HashSet<(Uuid, Uuid)>>,
}

impl ClientInner {
    fn remove_listener(&self, key: (Uuid, Uuid), id: Uuid) {
        let mut sessions = self.sessions.lock();
        if let Some(listeners) = sessions.get_mut(&key) {
            listeners.0.retain(|(owner, _)| *owner != id);
            if !listeners.0.is_empty() {
                return;
            }
        }
        sessions.remove(&key);
        // On disconnect the supervisor still needs the resume cursor.
        if !self.disconnected.load(Ordering::Acquire) {
            self.pending_events.lock().remove(&key);
            self.last_sequences.lock().remove(&key);
        }
        self.active_turns.lock().remove(&key);
    }

    fn diagnostic(&self, name: &'static str) -> Diagnostic {
        let mut event = Diagnostic::new(name);
        event.connection = self.connection;
        event
    }
}

// A partially written WebSocket frame cannot yield to a cancel or approval.
// Share a second, authenticated socket only while file requests overlap.
// The primary retains no live transfer socket after the last reply.
enum Transfers {
    Inline,
    Primary {
        url: url::Url,
        token: String,
        desktop_child: bool,
        epoch: Uuid,
        active: Mutex<Weak<DaemonClient>>,
    },
    Dedicated(TcpStream),
}

#[derive(Clone, Copy)]
struct LastSequence {
    epoch: Uuid,
    sequence: u64,
}

#[derive(Clone)]
pub struct DaemonClient {
    inner: Arc<ClientInner>,
    // Only client handles own senders. Dropping the last one wakes the
    // socket thread and closes this connection without stopping the daemon.
    outgoing: smol::channel::Sender<ClientMessage>,
}

/// An epoch pin is only needed when reconnecting to the same running worker.
/// A store pin remains valid across worker restarts.
#[derive(Clone, Copy, Default)]
pub(crate) struct ConnectionPins {
    pub instance_id: Option<Uuid>,
    pub store_id: Option<Uuid>,
    pub epoch: Option<Uuid>,
}

impl ConnectionPins {
    fn validate(self, info: &DaemonInfo) -> Result<(), ProbeError> {
        // Older managed gateways report the instance on their management
        // endpoint alone. The supervisor separately verifies its worker epoch.
        if self.instance_id.is_some_and(|expected| {
            info.installation_kind != Some(launcher_protocol::InstallationKind::Managed)
                || info.instance_id.is_some_and(|actual| actual != expected)
        }) {
            return Err(ProbeError::InstanceMismatch);
        }
        if (self.store_id.is_some() && info.store_id != self.store_id)
            || (self.epoch.is_some() && info.epoch != self.epoch)
        {
            return Err(ProbeError::StoreMismatch);
        }
        Ok(())
    }
}

/// A one-shot query must never print credentials, an untrusted rejection message
/// or the contents of an unexpected response on the CLI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbeError {
    InvalidAddress,
    Authentication,
    Protocol,
    Timeout,
    Connection,
    InvalidResponse,
    NotManaged,
    InstanceMismatch,
    StoreMismatch,
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidAddress => "expected a wss:// service address or a loopback ws:// address",
            Self::Authentication => "launcher-daemon authentication failed",
            Self::Protocol => "launcher-daemon protocol is incompatible with this client",
            Self::Timeout => "launcher-daemon version query timed out",
            Self::Connection => "could not establish a connection to launcher-daemon",
            Self::NotManaged => "management endpoint unavailable",
            Self::InstanceMismatch => "remote instance identity has changed",
            Self::StoreMismatch => "remote store identity has changed",
            Self::InvalidResponse => "launcher-daemon sent an invalid handshake response",
        })
    }
}

impl std::error::Error for ProbeError {}

impl DaemonClient {
    /// Validate an endpoint without reading credentials or touching the network.
    pub fn validate_address(address: &str) -> Result<(), ProbeError> {
        probe_url(address).map(|_| ())
    }

    /// Query only the authenticated hello. No supervisor, settings reads,
    /// subscriptions, retry loop or shutdown command are involved.
    pub fn probe(address: &str, token: &str, timeout: Duration) -> Result<DaemonInfo, ProbeError> {
        let url = probe_url(address)?;
        if token.is_empty() {
            return Err(ProbeError::Authentication);
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(ProbeError::Timeout)?;
        let mut socket = connect_probe(url, deadline)?;
        let hello = ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: token.into(),
            client_id: Uuid::new_v4(),
            resume_from: Vec::new(),
            resume_pages: None,
            supports_resync: None,
            expected_instance_id: None,
            expected_store_id: None,
            supports_chunks: None,
            supports_provider_receipts: None,
            supports_daemon_runtime: None,
            transfer_only: None,
            probe_only: Some(true),
        };
        write_json(&mut socket, &hello).map_err(|error| probe_failure(&error))?;
        let reply = read_server_message(&mut socket).map_err(|error| probe_failure(&error));
        let _ = socket.close(None);
        daemon_info(reply?)
    }

    /// The identity of this exact authenticated connection.
    pub fn daemon_info(&self) -> &DaemonInfo {
        &self.inner.info
    }

    pub fn connect(address: &str, token: String) -> anyhow::Result<Self> {
        Self::connect_with_resume(address, token, Vec::new())
    }

    pub fn connect_with_resume(
        address: &str,
        token: String,
        resume_from: Vec<ReplayCursor>,
    ) -> anyhow::Result<Self> {
        Self::connect_pinned(address, token, resume_from, None)
    }

    pub fn connect_pinned(
        address: &str,
        token: String,
        resume_from: Vec<ReplayCursor>,
        expected_instance_id: Option<Uuid>,
    ) -> anyhow::Result<Self> {
        Self::connect_with_pins(address, token, resume_from, expected_instance_id, None)
    }

    pub fn connect_with_pins(
        address: &str,
        token: String,
        resume_from: Vec<ReplayCursor>,
        expected_instance_id: Option<Uuid>,
        expected_store_id: Option<Uuid>,
    ) -> anyhow::Result<Self> {
        Self::connect_expected(
            address,
            token,
            resume_from,
            ConnectionPins {
                instance_id: expected_instance_id,
                store_id: expected_store_id,
                epoch: None,
            },
        )
    }

    pub(crate) fn connect_expected(
        address: &str,
        token: String,
        resume_from: Vec<ReplayCursor>,
        pins: ConnectionPins,
    ) -> anyhow::Result<Self> {
        Self::connect_endpoint(probe_url(address)?, token, resume_from, false, pins, None)
    }

    /// Only the address read from the local child process is allowed to use
    /// plaintext on a specifically selected LAN interface.
    pub(crate) fn connect_desktop_child(
        address: std::net::SocketAddr,
        token: String,
        resume_from: Vec<ReplayCursor>,
        pins: ConnectionPins,
    ) -> anyhow::Result<Self> {
        let client = Self::connect_endpoint(
            url::Url::parse(&format!("ws://{address}/v1"))?,
            token,
            resume_from,
            true,
            pins,
            None,
        )?;
        if cfg!(debug_assertions)
            && client
                .daemon_info()
                .capabilities
                .iter()
                .any(|c| c == "computerUseDev")
        {
            client.authorize_computer(crate::process::computer_use_host_key())?;
        }
        Ok(client)
    }

    fn connect_endpoint(
        url: url::Url,
        token: String,
        mut resume_from: Vec<ReplayCursor>,
        desktop_child: bool,
        pins: ConnectionPins,
        transfer_epoch: Option<Uuid>,
    ) -> anyhow::Result<Self> {
        use launcher_protocol::{MAX_RESUME_PAGES, RESUME_PAGE_SIZE};
        let started = Instant::now();
        let mut resync = HashSet::new();
        if resume_from.len() > MAX_RESUME_PAGES as usize * RESUME_PAGE_SIZE {
            resync.extend(resume_from.drain(..).map(|cursor| cursor.session_id));
        }
        let pages = resume_from.len().div_ceil(RESUME_PAGE_SIZE);
        let mut last_sequences: HashMap<_, _> = resume_from
            .iter()
            .map(|cursor| {
                (
                    (cursor.session_id, cursor.runtime_id),
                    LastSequence {
                        epoch: cursor.epoch,
                        sequence: cursor.sequence,
                    },
                )
            })
            .collect();
        // TCP, TLS, HTTP upgrade and the daemon handshake share the same
        // deadline. A silent proxy must not strand the reconnect supervisor.
        let mut socket = connect_socket(
            url.clone(),
            Instant::now() + Duration::from_secs(10),
            desktop_child,
            MAX_WIRE_MESSAGE_BYTES,
        )?;
        // A replacement peer may ignore identity pins. Keep remote session
        // and runtime IDs off the wire until its Hello passes validation.
        // Local children and unpinned callers retain the legacy inline layout.
        let defer_resume = !desktop_child
            && pages > 0
            && (pins.store_id.is_some() || pins.epoch.is_some() || pins.instance_id.is_some());
        let client_id = Uuid::new_v4();
        let encode = |cursors, resume_pages| {
            serde_json::to_string(&ClientMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                token: token.clone(),
                client_id,
                resume_from: cursors,
                resume_pages,
                supports_resync: Some(true),
                expected_instance_id: pins.instance_id,
                expected_store_id: pins.store_id,
                supports_chunks: Some(true),
                supports_provider_receipts: Some(true),
                supports_daemon_runtime: Some(true),
                transfer_only: transfer_epoch.map(|_| true),
                probe_only: None,
            })
        };
        let inline = if !defer_resume && pages <= 2 {
            Some(encode(resume_from.clone(), None)?)
                .filter(|wire| wire.len() <= launcher_protocol::MAX_HANDSHAKE_MESSAGE_BYTES)
        } else {
            None
        };
        let paged = inline.is_none();
        let hello = match inline {
            Some(hello) => hello,
            None if pages > 0 => encode(Vec::new(), Some(pages as u16))?,
            None => bail!("daemon handshake exceeds the message limit"),
        };
        if hello.len() > launcher_protocol::MAX_HANDSHAKE_MESSAGE_BYTES {
            bail!("daemon handshake exceeds the message limit");
        }
        socket.send(Message::Text(hello.into()))?;
        let info = daemon_info(read_server_message(&mut socket)?)?;
        // A legacy peer may silently ignore the expected identity in Hello.
        // Verify its reply before sending resume pages or opening any channel.
        pins.validate(&info)?;
        let dedicated = info.capabilities.iter().any(|c| c == "dedicatedTransfers");
        if transfer_epoch.is_some()
            && (!dedicated || info.epoch != transfer_epoch || info.instance_id != pins.instance_id)
        {
            bail!("launcher-daemon changed before attachment transfer");
        }
        if let Some(epoch) = info.epoch {
            last_sequences.retain(|&(session_id, _), cursor| {
                if cursor.epoch != epoch {
                    resync.insert(session_id);
                }
                cursor.epoch == epoch
            });
        }
        if paged && !info.capabilities.iter().any(|c| c == "pagedResume") {
            // A legacy server has already accepted the empty inline cursor set.
            // Reconcile from its snapshot instead of repeating an oversized hello.
            resync.extend(
                last_sequences
                    .drain()
                    .map(|((session_id, _), _)| session_id),
            );
        } else if paged {
            for chunk in resume_from.chunks(RESUME_PAGE_SIZE) {
                write_json(
                    &mut socket,
                    &ClientMessage::ResumePage {
                        cursors: chunk.to_vec(),
                    },
                )?;
            }
        }
        let stream = match socket.get_mut() {
            MaybeTlsStream::Plain(stream) => stream,
            MaybeTlsStream::Rustls(stream) => &mut stream.sock,
            _ => bail!("unsupported launcher-daemon transport"),
        };
        // The long-lived transport now owns nonblocking I/O and clears both
        // socket timeouts before polling. No timeout syscalls on this path.
        stream.deadline = None;
        let tcp = stream.tcp.try_clone()?;
        let transfers = if transfer_epoch.is_some() {
            Transfers::Dedicated(tcp.try_clone()?)
        } else if dedicated && let Some(epoch) = info.epoch {
            Transfers::Primary {
                url,
                token,
                desktop_child,
                epoch,
                active: Mutex::default(),
            }
        } else {
            Transfers::Inline
        };
        let (outgoing, outgoing_rx) = smol::channel::bounded(256);
        let mut connection =
            Connection::new(socket, tcp, outgoing_rx)?.with_write_progress(|socket| match socket {
                MaybeTlsStream::Plain(stream) => stream.written,
                MaybeTlsStream::Rustls(stream) => stream.sock.written,
                _ => 0,
            });
        if !desktop_child {
            connection = connection.with_heartbeat(Duration::from_secs(20));
        }
        let snapshot_count = resync.len();
        let inner = Self::inner(info, last_sequences, resync, Some(client_id), transfers);
        let thread_inner = inner.clone();
        std::thread::Builder::new()
            .name("launcher-daemon-client".into())
            .spawn(move || run_client(connection, thread_inner))
            .context("could not start launcher-daemon client thread")?;
        if transfer_epoch.is_none() {
            let mut opened = inner.diagnostic("connection.opened");
            opened.source = Some(if desktop_child { "local" } else { "remote" });
            opened.elapsed_ms = Some(started.elapsed().as_millis() as u64);
            opened.count = Some(resume_from.len());
            opened.emit();
            if snapshot_count > 0 {
                let mut event = inner.diagnostic("replay.resync_required");
                event.source = Some("handshake");
                event.count = Some(snapshot_count);
                event.warn();
            }
        }
        Ok(Self { inner, outgoing })
    }

    fn inner(
        info: DaemonInfo,
        last_sequences: HashMap<(Uuid, Uuid), LastSequence>,
        resync: HashSet<Uuid>,
        connection: Option<Uuid>,
        transfers: Transfers,
    ) -> Arc<ClientInner> {
        Arc::new(ClientInner {
            connection,
            info,
            transfers,
            pending: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            terminals: Mutex::new(HashMap::new()),
            pending_events: Mutex::new(HashMap::new()),
            task_state_subscribers: Mutex::new(Vec::new()),
            settings_subscribers: Mutex::new(Vec::new()),
            provider_config_subscribers: Mutex::new(Vec::new()),
            quota_subscribers: Mutex::new(Vec::new()),
            last_sequences: Mutex::new(last_sequences),
            disconnected: AtomicBool::new(connection.is_none()),
            disconnect_wakers: Mutex::new(Vec::new()),
            computer_access: AtomicUsize::new(0),
            awaiting_snapshot: Mutex::new(resync.clone()),
            resync: Mutex::new(resync),
            active_turns: Mutex::default(),
        })
    }

    /// A pending external connection can be rendered before the host is up.
    /// All requests fail locally and no shutdown command can reach a server.
    pub(crate) fn offline() -> Self {
        let (outgoing, _) = smol::channel::unbounded();
        Self {
            outgoing,
            inner: Self::inner(
                DaemonInfo {
                    instance_id: None,
                    store_id: None,
                    protocol_version: 0,
                    daemon_version: String::new(),
                    release_version: None,
                    build_id: None,
                    epoch: None,
                    installation_kind: None,
                    capabilities: Vec::new(),
                },
                HashMap::new(),
                HashSet::new(),
                None,
                Transfers::Inline,
            ),
        }
    }

    pub(crate) fn pause_if_idle(&self) -> bool {
        // Never wait for a handshake on the caller's thread. Hold the guard
        // until admission is closed so a concurrent transfer cannot slip in.
        let _admission = match &self.inner.transfers {
            Transfers::Primary { active, .. } => match active.try_lock() {
                Some(guard) if guard.strong_count() == 0 => Some(guard),
                _ => return false,
            },
            _ => None,
        };
        let pending = self.inner.pending.lock();
        if !pending.is_empty()
            || !self.outgoing.is_empty()
            || !self.inner.active_turns.lock().is_empty()
        {
            return false;
        }
        self.outgoing.close();
        true
    }

    pub fn take_resync_sessions(&self) -> HashSet<Uuid> {
        std::mem::take(&mut *self.inner.resync.lock())
    }

    pub fn restore_resync_sessions(&self, ids: HashSet<Uuid>) {
        self.inner
            .awaiting_snapshot
            .lock()
            .extend(ids.iter().copied());
        self.inner.resync.lock().extend(ids);
    }

    pub(crate) fn interrupted_snapshots(&self) -> HashSet<Uuid> {
        self.inner.awaiting_snapshot.lock().clone()
    }

    /// Resume only after the desktop has installed the authoritative snapshot.
    /// A newer gap supersedes the result of an earlier in-flight hydration.
    pub fn finish_snapshot(
        &self,
        session: Uuid,
        cursor: Option<launcher_protocol::model::RuntimeEventCursor>,
    ) {
        let sessions = self.inner.sessions.lock();
        let mut awaiting = self.inner.awaiting_snapshot.lock();
        if self.inner.resync.lock().contains(&session) || !awaiting.remove(&session) {
            return;
        }
        let mut exited = false;
        self.inner.pending_events.lock().retain(|key, events| {
            if key.0 != session {
                return true;
            }
            if let Some(cursor) = cursor
                && key.1 == cursor.runtime_id
            {
                events.retain(|e| {
                    // The snapshot contains the interrupted turn, but only
                    // this signal detaches the desktop's dead provider route.
                    if e.epoch == cursor.epoch && e.event.kind == "processExited" {
                        exited = true;
                        return true;
                    }
                    // HydrateSession only projects the transcript. Background
                    // frames have their own AttachSession watermark and can
                    // still be pending during a same-connection resync.
                    e.event.kind == "backgroundWork"
                        || e.epoch != cursor.epoch
                        || e.sequence > cursor.sequence
                });
            }
            if let Some(tx) = sessions.get(key) {
                while let Some(event) = events.pop_front() {
                    if let Err(event) = tx.deliver(event) {
                        events.push_front(event);
                        break;
                    }
                }
            }
            !events.is_empty()
        });
        // A gap clears the old replay cursor. A second disconnect before
        // the next event must resume from the snapshot we just installed.
        if !exited
            && let Some(cursor) = cursor
            && self
                .inner
                .info
                .epoch
                .is_none_or(|epoch| epoch == cursor.epoch)
            && sessions.contains_key(&(session, cursor.runtime_id))
        {
            let mut sequences = self.inner.last_sequences.lock();
            let position = sequences
                .entry((session, cursor.runtime_id))
                .or_insert(LastSequence {
                    epoch: cursor.epoch,
                    sequence: cursor.sequence,
                });
            if position.epoch == cursor.epoch {
                position.sequence = position.sequence.max(cursor.sequence);
            }
        }
    }

    pub fn retry_snapshots(&self, ids: HashSet<Uuid>) {
        self.restore_resync_sessions(ids);
        self.inner
            .task_state_subscribers
            .lock()
            .retain(|tx| tx.send(0).is_ok());
    }

    pub fn subscribe(&self, session_id: Uuid, runtime_id: Uuid) -> Receiver<SequencedEvent> {
        self.add_listener((session_id, runtime_id), Uuid::nil())
    }

    pub fn subscribe_runtime(&self, session_id: Uuid, runtime_id: Uuid) -> RuntimeSubscription {
        let key = (session_id, runtime_id);
        let id = Uuid::new_v4();
        RuntimeSubscription {
            inner: self.inner.clone(),
            key,
            id,
            events: self.add_listener(key, id),
        }
    }

    fn add_listener(&self, key: (Uuid, Uuid), id: Uuid) -> Receiver<SequencedEvent> {
        let (events, receiver) = unbounded();
        let mut sessions = self.inner.sessions.lock();
        if !self.is_disconnected() {
            let listeners = sessions.entry(key).or_default();
            if id.is_nil() {
                listeners.0.retain(|(owner, _)| !owner.is_nil());
            }
            listeners.0.push((id, events.clone()));
        }
        // Keep the subscription lock while draining the pre-subscription
        // replay queue. The socket thread takes these locks in the same order,
        // so a new live event cannot overtake older replayed events here.
        if !self.inner.awaiting_snapshot.lock().contains(&key.0)
            && let Some(buffered) = self.inner.pending_events.lock().remove(&key)
        {
            for event in buffered {
                let _ = events.send(event);
            }
        }
        receiver
    }

    /// Install before creating or attaching. Terminal replay uses the last
    /// byte block consumed by the emulator, independent of chat snapshots.
    /// A slow consumer gets a closed receiver and can reattach from that
    /// cursor without ever blocking the shared WebSocket reader.
    pub fn subscribe_terminal(
        &self,
        terminal: Uuid,
        runtime: Uuid,
    ) -> anyhow::Result<TerminalSubscription> {
        let key = (terminal, runtime);
        let (sender, events) = bounded(256);
        let mut routes = self.inner.terminals.lock();
        if routes.contains_key(&key) {
            bail!("Terminal already has a local subscription");
        }
        if !self.is_disconnected() {
            routes.insert(key, Some(sender));
        }
        Ok(TerminalSubscription {
            inner: self.inner.clone(),
            key,
            events,
        })
    }

    /// Whether two handles send through the same WebSocket connection.
    ///
    /// The daemon supervisor publishes replacement clients after a managed
    /// restart. Runtime adapters use this identity check to ignore the
    /// subscription's initial snapshot and wait for an actual replacement.
    pub fn same_connection(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn authorize_computer(&self, credential: Uuid) -> anyhow::Result<()> {
        let prior = self.inner.computer_access.load(Ordering::Acquire);
        anyhow::ensure!(
            cfg!(debug_assertions)
                && self
                    .daemon_info()
                    .capabilities
                    .iter()
                    .any(|c| c == "computerUseDev"),
            "Computer Use is unavailable"
        );
        let reply = self.request(
            Uuid::nil(),
            Uuid::nil(),
            Command::AuthorizeComputerUse { credential },
        )?;
        anyhow::ensure!(
            matches!(reply, ResponsePayload::Ack),
            "Computer Use authorization failed"
        );
        anyhow::ensure!(
            self.inner
                .computer_access
                .compare_exchange(prior, prior | 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
                && !self.is_disconnected(),
            "Computer Use authorization changed"
        );
        Ok(())
    }

    pub fn computer_authorized(&self) -> bool {
        cfg!(debug_assertions)
            && !self.is_disconnected()
            && self.inner.computer_access.load(Ordering::Acquire) & 1 != 0
    }

    pub fn is_disconnected(&self) -> bool {
        self.inner.disconnected.load(Ordering::Acquire)
    }

    pub(crate) fn wake_on_disconnect(&self, thread: std::thread::Thread) {
        if self.is_disconnected() {
            thread.unpark();
            return;
        }
        let mut wakers = self.inner.disconnect_wakers.lock();
        if self.is_disconnected() {
            drop(wakers);
            thread.unpark();
            return;
        }
        if !wakers.iter().any(|existing| existing.id() == thread.id()) {
            wakers.push(thread);
        }
    }

    pub fn unsubscribe(&self, session_id: Uuid, runtime_id: Uuid) {
        self.inner
            .remove_listener((session_id, runtime_id), Uuid::nil());
    }

    pub fn subscribe_task_state(&self) -> Receiver<u64> {
        let (events, receiver) = unbounded();
        self.inner.task_state_subscribers.lock().push(events);
        receiver
    }

    pub(crate) fn refresh_observed_settings(&self) {
        self.inner
            .settings_subscribers
            .lock()
            .retain(|tx| tx.send(0).is_ok());
    }

    pub fn subscribe_settings_changes(&self) -> Receiver<u64> {
        let (events, receiver) = unbounded();
        self.inner.settings_subscribers.lock().push(events);
        receiver
    }

    pub fn subscribe_provider_config_changes(&self) -> Receiver<ProviderKind> {
        let (events, receiver) = unbounded();
        self.inner.provider_config_subscribers.lock().push(events);
        receiver
    }

    pub fn subscribe_quota_updates(&self) -> Receiver<ProviderKind> {
        let (events, receiver) = unbounded();
        self.inner.quota_subscribers.lock().push(events);
        receiver
    }

    /// Keep one authenticated connection alive across every chunk. Dropping
    /// the final lease closes the lane, including its daemon-side staging area.
    pub fn transfer_connection(&self) -> anyhow::Result<Arc<DaemonClient>> {
        let Transfers::Primary {
            url,
            token,
            desktop_child,
            epoch,
            active,
        } = &self.inner.transfers
        else {
            return Ok(Arc::new(self.clone()));
        };
        let client = {
            let mut transfer = active.lock();
            if self.is_disconnected() || self.outgoing.is_closed() {
                bail!("launcher-daemon is disconnected");
            }
            if let Some(client) = transfer.upgrade() {
                client
            } else {
                let client = Arc::new(
                    Self::connect_endpoint(
                        url.clone(),
                        token.clone(),
                        Vec::new(),
                        *desktop_child,
                        ConnectionPins {
                            instance_id: self.inner.info.instance_id,
                            store_id: self.inner.info.store_id,
                            epoch: None,
                        },
                        Some(*epoch),
                    )
                    .inspect_err(|error| {
                        let mut event = self.inner.diagnostic("connection.transfer_failed");
                        event.operation = Some("transfer");
                        describe_connection_failure(&mut event, error);
                        event.error();
                    })?,
                );
                *transfer = Arc::downgrade(&client);
                client
            }
        };
        if self.is_disconnected() {
            client.interrupt_transfer();
            bail!("launcher-daemon disconnected during attachment transfer");
        }
        Ok(client)
    }

    pub fn request(
        &self,
        session_id: Uuid,
        runtime_id: Uuid,
        command: Command,
    ) -> anyhow::Result<ResponsePayload> {
        // A burst of simultaneous reattachments can fill a mailbox while
        // the socket is still healthy. Only retry an explicitly refused
        // read, never an ambiguous timeout or a provider control.
        if matches!(command, Command::AttachSession) {
            for delay in [25, 50, 100, 200, 400, 800] {
                let result = self.request_on_socket(
                    Uuid::new_v4(),
                    session_id,
                    runtime_id,
                    Command::AttachSession,
                    None,
                );
                if self.is_disconnected()
                    || !matches!(&result, Err(error) if error.to_string() == launcher_protocol::REQUEST_QUEUE_FULL)
                {
                    return result;
                }
                std::thread::sleep(Duration::from_millis(delay));
            }
        }
        if matches!(
            command,
            Command::Transfer { .. }
                | Command::StoreBlob { .. }
                | Command::ImportAttachment { .. }
                | Command::ReadBlob { .. }
                | Command::ReadAttachment { .. }
        ) && matches!(self.inner.transfers, Transfers::Primary { .. })
        {
            return self.transfer_connection()?.request_on_socket(
                Uuid::new_v4(),
                session_id,
                runtime_id,
                command,
                None,
            );
        }
        let catalog = matches!(command, Command::LoadTaskState);
        let result = self.request_on_socket(Uuid::new_v4(), session_id, runtime_id, command, None);
        // A refused catalog read consumes the notification before the
        // desktop can take the resync IDs. A waiting provider may publish
        // nothing else until its approval is visible. Wake the sync worker
        // only if a gap still needs attention on this same connection.
        if catalog
            && matches!(&result, Err(error) if error.to_string() == launcher_protocol::REQUEST_QUEUE_FULL)
            && !self.inner.resync.lock().is_empty()
        {
            let weak = Arc::downgrade(&self.inner);
            smol::spawn(async move {
                smol::Timer::after(Duration::from_secs(1)).await;
                if let Some(inner) = weak.upgrade()
                    && !inner.disconnected.load(Ordering::Acquire)
                    && !inner.resync.lock().is_empty()
                {
                    inner
                        .task_state_subscribers
                        .lock()
                        .retain(|tx| tx.send(0).is_ok());
                }
            })
            .detach();
        }
        result
    }

    pub fn update_provider_client(
        &self,
        provider: ProviderKind,
        expected_path: std::path::PathBuf,
        progress: UpdateProgress,
    ) -> anyhow::Result<ResponsePayload> {
        self.request_on_socket(
            Uuid::new_v4(),
            Uuid::nil(),
            Uuid::nil(),
            Command::UpdateProviderClient {
                provider,
                expected_path,
                report_progress: Some(true),
            },
            Some(progress),
        )
    }

    fn interrupt_transfer(&self) {
        if let Transfers::Dedicated(stream) = &self.inner.transfers {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }

    pub(crate) fn request_on_socket(
        &self,
        request_id: Uuid,
        session_id: Uuid,
        runtime_id: Uuid,
        command: Command,
        progress: Option<UpdateProgress>,
    ) -> anyhow::Result<ResponsePayload> {
        let trace = RpcTrace::new(self, request_id, session_id, runtime_id, &command);
        if self.inner.disconnected.load(Ordering::Acquire) {
            trace.failed("rpc.enqueue_failed", "disconnected");
            bail!("launcher-daemon is disconnected");
        }
        let timeout = request_timeout(&command);
        let (response, response_rx) = bounded(1);
        let mut pending = self.inner.pending.lock();
        if self.is_disconnected() {
            trace.failed("rpc.enqueue_failed", "disconnected");
            bail!("launcher-daemon is disconnected");
        }
        if pending.len() >= 112 {
            // Reserve sixteen of the 128 pending slots for controls.
            trace.failed("rpc.enqueue_failed", "pending_limit");
            bail!(launcher_protocol::REQUEST_QUEUE_FULL);
        }
        pending.insert(
            request_id,
            PendingResponse {
                progress,
                sender: ReplySink::Request(response),
                parts: Vec::new(),
                bytes: 0,
            },
        );
        drop(pending);
        let message = ClientMessage::Request(Request {
            request_id,
            session_id,
            runtime_id,
            command,
        });
        if let Err(error) = self.outgoing.try_send(message) {
            self.inner.pending.lock().remove(&request_id);
            trace.send_failed(error.is_full());
            if !self.outgoing.is_closed() {
                bail!(launcher_protocol::REQUEST_QUEUE_FULL);
            }
            bail!("launcher-daemon connection is closed");
        }
        match response_rx.recv_timeout(timeout) {
            Ok(result) => {
                trace.replied(&result);
                result
            }
            Err(error) => {
                self.inner.pending.lock().remove(&request_id);
                trace.failed(
                    "rpc.wait_failed",
                    if error.is_timeout() {
                        "timeout"
                    } else {
                        "disconnected"
                    },
                );
                Err(MissingReply(format!("timed out waiting for launcher-daemon: {error}")).into())
            }
        }
    }

    pub fn rejected_reply(error: &anyhow::Error) -> bool {
        error.is::<RejectedReply>()
    }

    /// Queue the request synchronously in WebSocket order. The caller can
    /// await the bounded reply elsewhere without stalling event delivery.
    pub fn request_control(
        &self,
        session_id: Uuid,
        runtime_id: Uuid,
        command: Command,
    ) -> anyhow::Result<impl Future<Output = anyhow::Result<()>> + Send + use<>> {
        let request_id = Uuid::new_v4();
        let trace = RpcTrace::new(self, request_id, session_id, runtime_id, &command);
        let (tx, rx) = smol::channel::bounded(1);
        let inner = self.inner.clone();
        {
            let mut pending = inner.pending.lock();
            let disconnected = self.is_disconnected();
            if disconnected || pending.len() >= 128 {
                trace.failed(
                    "rpc.enqueue_failed",
                    if disconnected {
                        "disconnected"
                    } else {
                        "pending_limit"
                    },
                );
                bail!("launcher-daemon is disconnected or busy");
            }
            pending.insert(
                request_id,
                PendingResponse {
                    progress: None,
                    sender: ReplySink::Control(tx),
                    parts: Vec::new(),
                    bytes: 0,
                },
            );
        }
        if let Err(error) = self.outgoing.try_send(ClientMessage::Request(Request {
            request_id,
            session_id,
            runtime_id,
            command,
        })) {
            inner.pending.lock().remove(&request_id);
            trace.send_failed(error.is_full());
            bail!("launcher-daemon connection is closed");
        }
        Ok(async move {
            smol::future::race(
                async {
                    let Ok(result) = rx.recv().await else {
                        trace.failed("rpc.wait_failed", "disconnected");
                        bail!("launcher-daemon disconnected");
                    };
                    if result
                        .as_ref()
                        .is_ok_and(|payload| !matches!(payload, ResponsePayload::Ack))
                    {
                        trace.failed("rpc.client_failed", "invalid_ack");
                        bail!("invalid launcher-daemon acknowledgement");
                    }
                    trace.replied(&result);
                    result.map(|_| ())
                },
                async {
                    smol::Timer::after(REQUEST_TIMEOUT).await;
                    inner.pending.lock().remove(&request_id);
                    trace.failed("rpc.wait_failed", "timeout");
                    Err(anyhow!("launcher-daemon did not acknowledge the request"))
                },
            )
            .await
        })
    }

    pub fn notify(
        &self,
        session_id: Uuid,
        runtime_id: Uuid,
        command: Command,
    ) -> anyhow::Result<()> {
        let trace = RpcTrace::new(self, Uuid::nil(), session_id, runtime_id, &command);
        if self.inner.disconnected.load(Ordering::Acquire) {
            trace.failed("rpc.enqueue_failed", "disconnected");
            bail!("launcher-daemon is disconnected");
        }
        self.outgoing
            .try_send(ClientMessage::Request(Request {
                // The nil request id is reserved for fire-and-forget controls;
                // the daemon executes them in the runtime mailbox but does
                // not allocate or send a response.
                request_id: Uuid::nil(),
                session_id,
                runtime_id,
                command,
            }))
            .map_err(|error| {
                trace.send_failed(error.is_full());
                anyhow!("launcher-daemon connection is closed")
            })
    }

    pub fn last_sequences(&self) -> Vec<ReplayCursor> {
        // Reconnect from the last delivered event, not the last received
        // frame. A replacement connection may itself drop before AttachSession
        // completes. Its pre-subscription queue won't move to the next socket.
        let _sessions = self.inner.sessions.lock();
        let pending = self.inner.pending_events.lock();
        self.inner
            .last_sequences
            .lock()
            .iter()
            .map(|(&(session_id, runtime_id), cursor)| ReplayCursor {
                session_id,
                runtime_id,
                epoch: cursor.epoch,
                sequence: pending
                    .get(&(session_id, runtime_id))
                    .and_then(|events| events.front())
                    .map_or(cursor.sequence, |event| event.sequence.saturating_sub(1)),
            })
            .collect()
    }

    pub fn shutdown(&self) {
        let _ = self.outgoing.try_send(ClientMessage::Shutdown);
    }
}

fn daemon_info(reply: ServerMessage) -> Result<DaemonInfo, ProbeError> {
    match reply {
        ServerMessage::Hello {
            protocol_version, ..
        } if protocol_version != PROTOCOL_VERSION => Err(ProbeError::Protocol),
        ServerMessage::Hello {
            store_id: Some(id), ..
        } if id.is_nil() => Err(ProbeError::InvalidResponse),
        ServerMessage::Hello {
            protocol_version,
            daemon_version,
            instance_id,
            store_id,
            release_version,
            build_id,
            epoch,
            installation_kind,
            capabilities,
            ..
        } => Ok(DaemonInfo {
            instance_id,
            store_id,
            protocol_version,
            daemon_version,
            release_version: release_version.filter(|version| !version.trim().is_empty()),
            build_id: build_id.filter(|id| !id.trim().is_empty()),
            epoch,
            installation_kind,
            capabilities: capabilities.unwrap_or_default(),
        }),
        // v9 rejects an incompatible protocol before authenticating.
        ServerMessage::Rejected { message } if message.starts_with("protocol ") => {
            Err(ProbeError::Protocol)
        }
        // A managed upgrade briefly rejects business connections. This is a
        // retryable outage, not a reason to discard credentials or stop retries.
        ServerMessage::Rejected { message } if message == "maintenance in progress" => {
            Err(ProbeError::Connection)
        }
        ServerMessage::Rejected { message } if message == "instance mismatch" => {
            Err(ProbeError::InstanceMismatch)
        }
        ServerMessage::Rejected { message } if message == "store mismatch" => {
            Err(ProbeError::StoreMismatch)
        }
        ServerMessage::Rejected { .. } => Err(ProbeError::Authentication),
        _ => Err(ProbeError::InvalidResponse),
    }
}

pub(super) fn probe_url(address: &str) -> Result<url::Url, ProbeError> {
    let address = address.trim();
    let authority = address.split_once("://").map_or(address, |(_, tail)| tail);
    let (host, path) = authority.split_once('/').unwrap_or((authority, ""));
    if host.is_empty()
        || host.ends_with(':')
        || !matches!(path, "" | "v1")
        || address.contains(['@', '?', '#', '\\'])
        || address.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(ProbeError::InvalidAddress);
    }
    let mut url = url::Url::parse(&if address.contains("://") {
        address.to_owned()
    } else {
        format!("ws://{address}")
    })
    .map_err(|_| ProbeError::InvalidAddress)?;
    let loopback = match url.host().ok_or(ProbeError::InvalidAddress)? {
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
        url::Host::Domain(name) => name == "localhost",
    };
    if !matches!(url.port_or_known_default(), Some(1..))
        || !(url.scheme() == "wss" || url.scheme() == "ws" && loopback)
    {
        return Err(ProbeError::InvalidAddress);
    }
    url.set_path("/v1");
    Ok(url)
}

pub(super) fn time_left(deadline: Instant) -> Result<Duration, ProbeError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or(ProbeError::Timeout)
}

// Recompute the remaining deadline on every I/O, including TLS and HTTP
// handshakes. A stream of pings or partial frames must not reset the timeout.
pub(super) struct ProbeStream {
    tcp: TcpStream,
    deadline: Option<Instant>,
    written: u64,
}

impl io::Read for ProbeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(deadline) = self.deadline {
            self.tcp.set_read_timeout(Some(
                time_left(deadline).map_err(|_| io::ErrorKind::TimedOut)?,
            ))?;
        }
        self.tcp.read(buf)
    }
}

impl io::Write for ProbeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(deadline) = self.deadline {
            self.tcp.set_write_timeout(Some(
                time_left(deadline).map_err(|_| io::ErrorKind::TimedOut)?,
            ))?;
        }
        let n = self.tcp.write(buf)?;
        self.written = self.written.wrapping_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

pub(super) fn probe_failure(error: &anyhow::Error) -> ProbeError {
    if retryable_error(error.as_ref()) {
        ProbeError::Timeout
    } else if error.is::<serde_json::Error>() {
        ProbeError::InvalidResponse
    } else {
        ProbeError::Connection
    }
}

pub(super) fn connect_probe(
    url: url::Url,
    deadline: Instant,
) -> Result<WebSocket<MaybeTlsStream<ProbeStream>>, ProbeError> {
    connect_socket(url, deadline, false, 64 * 1024)
}

pub(super) fn connect_socket(
    url: url::Url,
    deadline: Instant,
    desktop_child: bool,
    max_bytes: usize,
) -> Result<WebSocket<MaybeTlsStream<ProbeStream>>, ProbeError> {
    // DNS and system certificate loading can block independently of socket
    // timeouts. Bound the caller's wait, and keep credentials off this worker.
    let (tx, rx) = bounded(1);
    std::thread::Builder::new()
        .name("launcher-daemon-probe".into())
        .spawn(move || {
            let _ = tx.send(open_probe_socket(url, deadline, desktop_child, max_bytes));
        })
        .map_err(|_| ProbeError::Connection)?;
    let socket = rx.recv_timeout(time_left(deadline)?).map_err(|error| {
        if error.is_timeout() {
            ProbeError::Timeout
        } else {
            ProbeError::Connection
        }
    })??;
    Ok(socket)
}

fn open_probe_socket(
    url: url::Url,
    deadline: Instant,
    desktop_child: bool,
    max_bytes: usize,
) -> Result<WebSocket<MaybeTlsStream<ProbeStream>>, ProbeError> {
    let addrs = url
        .socket_addrs(|| None)
        .map_err(|_| ProbeError::Connection)?;
    for addr in addrs {
        // Even a local name must resolve to loopback for a plaintext probe.
        if !desktop_child && url.scheme() == "ws" && !addr.ip().is_loopback() {
            continue;
        }
        let tcp = match TcpStream::connect_timeout(&addr, time_left(deadline)?) {
            Ok(tcp) => tcp,
            Err(error) if retryable_io(&error) => return Err(ProbeError::Timeout),
            Err(_) => continue,
        };
        let config = WebSocketConfig::default()
            .max_frame_size(Some(max_bytes))
            .max_message_size(Some(max_bytes));
        // One HTTP upgrade to exactly this endpoint. In particular, do not
        // follow a redirect to a different host before sending the token.
        return tungstenite::client_tls_with_config(
            url.as_str(),
            ProbeStream {
                tcp,
                deadline: Some(deadline),
                written: 0,
            },
            Some(config),
            None,
        )
        .map(|(socket, _)| socket)
        .map_err(|error| match error {
            tungstenite::HandshakeError::Interrupted(_) => ProbeError::Timeout,
            tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response))
                if url.path() == "/manage/v1"
                    && response.status() == tungstenite::http::StatusCode::NOT_FOUND =>
            {
                ProbeError::NotManaged
            }
            tungstenite::HandshakeError::Failure(error) if retryable_error(&error) => {
                ProbeError::Timeout
            }
            _ => ProbeError::Connection,
        });
    }
    Err(ProbeError::Connection)
}

// Handshake errors may carry server-controlled HTTP bodies.
pub(super) fn describe_connection_failure(event: &mut Diagnostic, error: &anyhow::Error) {
    if let Some(problem) = error.downcast_ref::<ProbeError>() {
        event.cause = Some(match problem {
            ProbeError::InvalidAddress => "invalid_address",
            ProbeError::Authentication => "authentication",
            ProbeError::Protocol => "protocol_mismatch",
            ProbeError::Timeout => "timeout",
            ProbeError::Connection => "connection_failed",
            ProbeError::InvalidResponse => "invalid_response",
            ProbeError::NotManaged => "not_managed",
            ProbeError::InstanceMismatch => "instance_mismatch",
            ProbeError::StoreMismatch => "store_mismatch",
        });
    } else {
        event.classify_error_only(error.root_cause());
    }
}

fn describe_socket_error(event: &mut Diagnostic, error: &tungstenite::Error) {
    match error {
        tungstenite::Error::Io(io) => {
            event.classify_error_only(io);
            event.cause.get_or_insert("socket_io");
        }
        tungstenite::Error::Protocol(_) => event.cause = Some("protocol"),
        tungstenite::Error::Capacity(_) => event.cause = Some("capacity"),
        tungstenite::Error::Tls(_) => event.cause = Some("tls"),
        _ => event.cause = Some("transport_error"),
    }
}

fn run_client(
    mut connection: Connection<MaybeTlsStream<ProbeStream>, ClientMessage>,
    inner: Arc<ClientInner>,
) {
    let started = Instant::now();
    let mut payload_window = started;
    let mut largest_payload = 0;
    let mut closed = inner.diagnostic("connection.closed");
    loop {
        let event = match connection.recv() {
            Ok(Some(event)) => event,
            Ok(None) => break,
            Err(error) => {
                closed.operation = Some("receive");
                describe_socket_error(&mut closed, &error);
                break;
            }
        };
        match event {
            Event::Outgoing(message) => {
                let Ok(text) = serde_json::to_string(&message) else {
                    closed.cause = Some("encode_failed");
                    break;
                };
                if matches!(message, ClientMessage::Shutdown) {
                    closed.operation = Some("shutdown");
                    if let Err(error) = connection.send_text(text) {
                        describe_socket_error(&mut closed, &error);
                    }
                    connection.close();
                    break;
                }
                // A slow socket can outlive the caller's wait budget. Don't
                // start a queued operation after its request has expired.
                if let ClientMessage::Request(request) = &message
                    && !request.request_id.is_nil()
                    && !inner.pending.lock().contains_key(&request.request_id)
                {
                    continue;
                }
                if let Err(error) = connection.send_queued(text) {
                    closed.operation = Some("send");
                    describe_socket_error(&mut closed, &error);
                    break;
                }
            }
            Event::Incoming(text) => {
                let Ok(message) = serde_json::from_str::<ServerMessage>(text.as_ref()) else {
                    let mut event = inner.diagnostic("connection.invalid_response");
                    event.output_bytes = Some(text.len() as u64);
                    event.warn();
                    continue;
                };
                // Sample only new large high-water marks on the socket thread.
                // No extra serialization, payload copies, or user text in logs.
                if text.len() >= 1024 * 1024 {
                    if payload_window.elapsed() >= Duration::from_secs(30) {
                        payload_window = std::time::Instant::now();
                        largest_payload = 0;
                    }
                    if text.len() > largest_payload {
                        largest_payload = text.len();
                        record_large_message(&inner, &message, text.len());
                    }
                }
                drop(text);
                match message {
                    ServerMessage::ResponseChunk {
                        request_id,
                        index,
                        last,
                        data,
                    } => {
                        receive_chunk(&inner, request_id, index, last, data);
                    }
                    ServerMessage::ProviderUpdateProgress { request_id, stage } => {
                        if let Some(tx) = inner
                            .pending
                            .lock()
                            .get(&request_id)
                            .and_then(|p| p.progress.as_ref())
                        {
                            let _ = tx.try_send((request_id, stage));
                        }
                    }
                    ServerMessage::Response {
                        request_id,
                        outcome,
                    } => {
                        let pending = inner.pending.lock().remove(&request_id);
                        if let Some(pending) = pending {
                            let complete = pending.parts.is_empty();
                            finish_response(pending, complete.then_some(outcome));
                        }
                    }
                    ServerMessage::Event(event)
                        if event.sequence == 0 && event.event.kind == "computerUseUpdated" =>
                    {
                        if event.session_id.is_nil()
                            && event.runtime_id.is_nil()
                            && event.event.payload["accessRevoked"].as_bool() == Some(true)
                        {
                            let _ = inner.computer_access.try_update(
                                Ordering::AcqRel,
                                Ordering::Acquire,
                                |value| Some((value & !1).wrapping_add(2)),
                            );
                            continue;
                        }
                        if cfg!(debug_assertions)
                            && let Some(tx) = inner
                                .sessions
                                .lock()
                                .get(&(event.session_id, event.runtime_id))
                        {
                            let _ = tx.deliver(event);
                        }
                    }
                    ServerMessage::Event(event) if event.event.kind.starts_with("terminal") => {
                        let key = (event.session_id, event.runtime_id);
                        let mut routes = inner.terminals.lock();
                        if let Some(route) = routes.get_mut(&key)
                            && let Some(tx) = route.as_ref()
                            && let Err(error) = tx.try_send(event)
                        {
                            if error.is_full() {
                                let mut event = inner.diagnostic("terminal.reader_overflow");
                                event.session = Some(key.0);
                                event.runtime = Some(key.1);
                                event.cap = tx.capacity();
                                event.warn();
                            }
                            *route = None;
                        }
                    }
                    ServerMessage::Event(event) => {
                        let mut sessions = inner.sessions.lock();
                        let should_deliver = {
                            let mut sequences = inner.last_sequences.lock();
                            let previous = sequences
                                .entry((event.session_id, event.runtime_id))
                                .or_insert(LastSequence {
                                    epoch: event.epoch,
                                    sequence: 0,
                                });
                            if previous.epoch == event.epoch && event.sequence <= previous.sequence
                            {
                                false
                            } else {
                                previous.epoch = event.epoch;
                                previous.sequence = event.sequence;
                                true
                            }
                        };
                        if should_deliver {
                            let key = (event.session_id, event.runtime_id);
                            match event.event.kind.as_str() {
                                "turnStarted" => {
                                    inner.active_turns.lock().insert(key);
                                }
                                "turnFinished" | "processExited" => {
                                    inner.active_turns.lock().remove(&key);
                                    if event.event.kind == "processExited" {
                                        inner.last_sequences.lock().remove(&key);
                                    }
                                }
                                _ => {}
                            }
                            let event = if let Some(events) = sessions.get(&key)
                                && !inner.awaiting_snapshot.lock().contains(&key.0)
                            {
                                let Err(event) = events.deliver(event) else {
                                    continue;
                                };
                                sessions.remove(&key);
                                event
                            } else {
                                event
                            };
                            let mut pending = inner.pending_events.lock();
                            let buffered = pending.entry(key).or_default();
                            buffered.push_back(event);
                            if buffered.len() > MAX_BUFFERED_EVENTS_PER_RUNTIME {
                                let mut event = inner.diagnostic("replay.buffer_overflow");
                                event.session = Some(key.0);
                                event.runtime = Some(key.1);
                                event.cap = Some(MAX_BUFFERED_EVENTS_PER_RUNTIME);
                                event.warn();
                                buffered.clear();
                                inner.awaiting_snapshot.lock().insert(key.0);
                                inner.last_sequences.lock().remove(&key);
                                if inner.resync.lock().insert(key.0) {
                                    inner
                                        .task_state_subscribers
                                        .lock()
                                        .retain(|tx| tx.send(0).is_ok());
                                }
                            }
                        }
                    }
                    ServerMessage::ResyncRequired { session_ids } => {
                        let ids: HashSet<_> = session_ids.into_iter().collect();
                        let mut event = inner.diagnostic("replay.resync_required");
                        event.source = Some("daemon");
                        event.count = Some(ids.len());
                        event.warn();
                        let _sessions = inner.sessions.lock();
                        inner.awaiting_snapshot.lock().extend(ids.iter().copied());
                        inner
                            .last_sequences
                            .lock()
                            .retain(|(id, _), _| !ids.contains(id));
                        inner
                            .pending_events
                            .lock()
                            .retain(|(id, _), _| !ids.contains(id));
                        inner.resync.lock().extend(ids);
                        inner
                            .task_state_subscribers
                            .lock()
                            .retain(|tx| tx.send(0).is_ok());
                    }
                    ServerMessage::TaskStateChanged { revision, .. } => {
                        inner
                            .task_state_subscribers
                            .lock()
                            .retain(|subscriber| subscriber.send(revision).is_ok());
                    }
                    ServerMessage::SettingsChanged { revision } => {
                        inner
                            .settings_subscribers
                            .lock()
                            .retain(|subscriber| subscriber.send(revision).is_ok());
                    }
                    ServerMessage::ProviderConfigChanged { provider } => {
                        inner
                            .provider_config_subscribers
                            .lock()
                            .retain(|subscriber| subscriber.send(provider).is_ok());
                    }
                    ServerMessage::ComposerDraftsChanged { .. } => {}
                    ServerMessage::QuotaUpdated { provider } => {
                        inner
                            .quota_subscribers
                            .lock()
                            .retain(|subscriber| subscriber.send(provider).is_ok());
                    }
                    ServerMessage::ShuttingDown => {
                        closed.operation = Some("daemon_shutdown");
                        break;
                    }
                    ServerMessage::Rejected { message } => {
                        let mut event = inner.diagnostic("connection.rejected");
                        event.classify_only(&message);
                        event.warn();
                    }
                    ServerMessage::Hello { .. } => {}
                }
            }
        }
    }
    drop(connection);

    inner.disconnected.store(true, Ordering::Release);
    for thread in std::mem::take(&mut *inner.disconnect_wakers.lock()) {
        thread.unpark();
    }
    let pending = std::mem::take(&mut *inner.pending.lock());
    closed.elapsed_ms = Some(started.elapsed().as_millis() as u64);
    closed.count = Some(pending.len());
    if closed.cause.is_some() || closed.os_error.is_some() || !pending.is_empty() {
        closed.warn();
    } else if !matches!(&inner.transfers, Transfers::Dedicated(_)) {
        closed.emit();
    }
    for (_, response) in pending {
        response.sender.send(Err(
            MissingReply("launcher-daemon disconnected".into()).into()
        ));
    }
    // Closing the desktop transport is not evidence that a daemon-owned
    // provider exited. Drop the subscription senders so runtime adapters can
    // hand off to a replacement client and ask the daemon whether the same
    // runtime still exists. Real provider exits arrive through the replayable
    // `processExited` event emitted by the daemon.
    drop(std::mem::take(&mut *inner.sessions.lock()));
    inner.terminals.lock().clear();
    inner.task_state_subscribers.lock().clear();
    inner.settings_subscribers.lock().clear();
    inner.provider_config_subscribers.lock().clear();
    inner.quota_subscribers.lock().clear();
    // Notify primary subscribers first. A concurrent attachment handshake
    // may still hold its slot until the bounded connect deadline.
    if let Transfers::Primary { active, .. } = &inner.transfers
        && let Some(client) = active.lock().upgrade()
    {
        client.interrupt_transfer();
    }
}

fn record_large_message(inner: &ClientInner, message: &ServerMessage, bytes: usize) {
    let mut event = inner.diagnostic("connection.large_payload");
    event.operation = Some(match message {
        ServerMessage::Response {
            request_id,
            outcome: ResponseOutcome::Ok { payload },
        } => {
            event.request = Some(*request_id);
            match payload {
                ResponsePayload::BlobData { .. } => "blob",
                ResponsePayload::Session { .. } => "session",
                ResponsePayload::TaskState { .. } => "task_state",
                ResponsePayload::UsageHistory { .. } => "usage_history",
                ResponsePayload::Workspace {
                    result: launcher_protocol::WorkspaceResult::ReviewDiff { .. },
                } => "review_diff",
                ResponsePayload::Workspace { .. } => "workspace",
                _ => "other_response",
            }
        }
        ServerMessage::Event(_) => "runtime_event",
        _ => "other",
    });
    event.output_bytes = Some(bytes as u64);
    event.count = Some(inner.pending.lock().len());
    event.sample_memory();
    event.warn();
}

fn retryable_io(error: &io::Error) -> bool {
    retryable_error(error)
}

fn retryable_error(error: &(dyn std::error::Error + 'static)) -> bool {
    if let Some(error) = error.downcast_ref::<io::Error>() {
        if matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
        ) {
            return true;
        }
        #[cfg(unix)]
        if error.raw_os_error() == Some(libc::EAGAIN)
            || error.raw_os_error() == Some(libc::EWOULDBLOCK)
        {
            return true;
        }
    }
    error.source().is_some_and(retryable_error)
}

fn write_json<S: io::Read + io::Write, T: serde::Serialize>(
    socket: &mut WebSocket<S>,
    value: &T,
) -> anyhow::Result<()> {
    let payload = serde_json::to_string(value)?;
    socket.send(Message::Text(payload.into()))?;
    Ok(())
}

fn read_server_message<S: io::Read + io::Write>(
    socket: &mut WebSocket<S>,
) -> anyhow::Result<ServerMessage> {
    loop {
        match socket.read()? {
            Message::Text(text) => return Ok(serde_json::from_str(text.as_ref())?),
            Message::Ping(_) => socket.flush()?,
            Message::Close(_) => bail!("launcher-daemon closed during handshake"),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::net::TcpListener;

    #[test]
    fn updates_and_commit_generation_allow_for_the_provider_budget() {
        let generate = Command::Workspace {
            operation: launcher_protocol::WorkspaceOperation::GenerateCommitMessage {
                cwd: "/project".into(),
                repository: None,
                include_unstaged: false,
                invocation: launcher_protocol::git::AgentInvocation {
                    provider: ProviderKind::Codex,
                    binary: "codex".into(),
                    model: None,
                    reasoning_effort: None,
                },
            },
        };
        assert_eq!(request_timeout(&generate), Duration::from_secs(300));
        assert_eq!(
            request_timeout(&Command::UpdateProviderClient {
                provider: ProviderKind::Pi,
                expected_path: "/bin/pi".into(),
                report_progress: Some(true),
            }),
            Duration::from_secs(300)
        );
        assert_eq!(request_timeout(&Command::GetSettings), REQUEST_TIMEOUT);
    }

    fn accept_attachment_peer(
        listener: &TcpListener,
        epoch: Uuid,
        dedicated: bool,
    ) -> WebSocket<TcpStream> {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut ws = tungstenite::accept(tcp).unwrap();
        let hello: serde_json::Value =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(hello["transferOnly"].as_bool(), dedicated.then_some(true));
        assert_eq!(hello["resumeFrom"], json!([]));
        write_json(
            &mut ws,
            &json!({"type":"hello","protocolVersion":PROTOCOL_VERSION,"daemonVersion":"test",
                "epoch":epoch,"capabilities":["dedicatedTransfers"]}),
        )
        .unwrap();
        ws
    }

    #[test]
    fn terminal_overflow_does_not_block_rpc_or_pollute_chat_replay() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let id = Uuid::new_v4();
        let runtime = Uuid::new_v4();
        let server = std::thread::spawn(move || {
            let epoch = Uuid::new_v4();
            let mut ws = accept_attachment_peer(&listener, epoch, false);
            for count in [300, 1] {
                let request: serde_json::Value =
                    serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
                // Terminal events have their own output cursor. The transport
                // sequence is allowed to repeat across attachments.
                let event = ServerMessage::Event(SequencedEvent {
                    session_id: id,
                    runtime_id: runtime,
                    epoch,
                    sequence: 1,
                    event: launcher_protocol::WireDriverEvent::new(
                        "terminalReady",
                        json!({ "sequence": 7 }),
                    ),
                });
                for _ in 0..count {
                    write_json(&mut ws, &event).unwrap();
                }
                write_json(
                    &mut ws,
                    &json!({"type":"response","requestId":request["requestId"],
                    "outcome":{"status":"ok","payload":{"type":"ack"}}}),
                )
                .unwrap();
            }
        });
        let client = DaemonClient::connect(&address, "test".into()).unwrap();
        let chat = client.subscribe(id, runtime);
        for count in [256, 1] {
            let sub = client.subscribe_terminal(id, runtime).unwrap();
            assert!(client.subscribe_terminal(id, runtime).is_err());
            client.request(id, runtime, Command::Cancel).unwrap();
            assert_eq!(sub.events().try_iter().count(), count);
            if count == 256 {
                assert!(matches!(
                    sub.events().try_recv(),
                    Err(crossbeam_channel::TryRecvError::Disconnected)
                ));
            }
            assert!(chat.is_empty());
            assert!(client.last_sequences().is_empty());
            assert!(client.inner.pending_events.lock().is_empty());
        }
        server.join().unwrap();
    }

    #[test]
    fn pending_attachment_does_not_block_cancel_and_is_aborted_with_its_parent() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (ready, started) = bounded(1);
        let peer = std::thread::spawn(move || {
            let epoch = Uuid::new_v4();
            let mut primary = accept_attachment_peer(&listener, epoch, false);
            let mut transfer = accept_attachment_peer(&listener, epoch, true);
            // Withhold reads until the other connection has delivered Cancel.
            ready.send(()).unwrap();
            let req: serde_json::Value =
                serde_json::from_str(primary.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(req["command"]["type"], "cancel");
            write_json(
                &mut primary,
                &json!({"type":"response","requestId":req["requestId"],
                "outcome":{"status":"ok","payload":{"type":"ack"}}}),
            )
            .unwrap();
            let upload: ClientMessage =
                serde_json::from_str(transfer.read().unwrap().to_text().unwrap()).unwrap();
            assert!(matches!(
                upload,
                ClientMessage::Request(Request {
                    command: Command::StoreBlob { .. },
                    ..
                })
            ));
            primary.close(None).unwrap();
            assert!(!matches!(transfer.read(), Ok(Message::Text(_))));
        });
        let client = DaemonClient::connect(&addr, "test".into()).unwrap();
        let sender = client.clone();
        let upload = std::thread::spawn(move || {
            sender.request(
                Uuid::nil(),
                Uuid::nil(),
                Command::StoreBlob {
                    mime_type: "application/octet-stream".into(),
                    bytes: vec![5; 1024 * 1024],
                },
            )
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!client.pause_if_idle());
        let cancel = client
            .request_control(Uuid::nil(), Uuid::nil(), Command::Cancel)
            .unwrap();
        smol::block_on(cancel).unwrap();
        assert!(upload.join().unwrap().is_err());
        peer.join().unwrap();
    }

    #[test]
    fn attachment_does_not_follow_a_restarted_worker_or_retry_inline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let peer = std::thread::spawn(move || {
            let _primary = accept_attachment_peer(&listener, Uuid::new_v4(), false);
            let mut transfer = accept_attachment_peer(&listener, Uuid::new_v4(), true);
            assert!(!matches!(transfer.read(), Ok(Message::Text(_))));
        });
        let client = DaemonClient::connect(&addr, "test".into()).unwrap();
        let result = client.request(
            Uuid::nil(),
            Uuid::nil(),
            Command::ReadBlob {
                reference: "local".into(),
            },
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("changed before attachment")
        );
        peer.join().unwrap();
    }

    #[test]
    fn remote_connections_reject_plaintext_networks_before_dialing() {
        for url in [
            "ws://192.0.2.10:34123",
            "example.test:34123",
            "wss://example.test/manage/v1",
        ] {
            let err = DaemonClient::connect(url, "never-sent".into())
                .err()
                .unwrap();
            assert!(matches!(
                err.downcast_ref::<ProbeError>(),
                Some(ProbeError::InvalidAddress)
            ));
        }
    }

    #[test]
    fn only_an_explicitly_overloaded_attachment_is_retried() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let busy = launcher_protocol::REQUEST_QUEUE_FULL;
        let server = std::thread::spawn(move || {
            let mut ws = accept_attachment_peer(&listener, Uuid::new_v4(), false);
            for (operation, error) in [
                ("attachSession", Some(busy)),
                ("attachSession", None),
                ("attachSession", Some("attachment failed")),
                ("cancel", Some(busy)),
            ] {
                let req: serde_json::Value =
                    serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
                assert_eq!(req["command"]["type"], operation);
                let outcome = match error {
                    Some(message) => json!({"status":"error","error":{"message": message}}),
                    None => json!({"status":"ok","payload":{"type":"sessionRuntime",
                        "runtimeId":null,"supportsSteer":false}}),
                };
                write_json(
                    &mut ws,
                    &json!({"type":"response","requestId":req["requestId"],"outcome":outcome}),
                )
                .unwrap();
            }
        });
        let client = DaemonClient::connect(&address, "test".into()).unwrap();
        let id = Uuid::new_v4();
        let request = |command| client.request(id, Uuid::nil(), command);
        assert!(matches!(
            request(Command::AttachSession).unwrap(),
            ResponsePayload::SessionRuntime {
                runtime_id: None,
                ..
            }
        ));
        assert_eq!(
            request(Command::AttachSession).unwrap_err().to_string(),
            "attachment failed"
        );
        assert_eq!(request(Command::Cancel).unwrap_err().to_string(), busy);
        server.join().unwrap();
    }

    #[test]
    fn refused_catalog_read_wakes_the_waiting_snapshot_without_more_events() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (done, release) = bounded(1);
        let server = std::thread::spawn(move || {
            let mut ws = accept_attachment_peer(&listener, Uuid::new_v4(), false);
            let req: serde_json::Value =
                serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(req["command"]["type"], "loadTaskState");
            write_json(&mut ws, &json!({
                "type": "response", "requestId": req["requestId"],
                "outcome": {"status":"error","error":{"message":launcher_protocol::REQUEST_QUEUE_FULL}}
            })).unwrap();
            let _ = release.recv_timeout(Duration::from_secs(6));
        });
        let client = DaemonClient::connect(&address, "test".into()).unwrap();
        let revisions = client.subscribe_task_state();
        let id = Uuid::new_v4();
        client.restore_resync_sessions(HashSet::from([id]));
        assert!(
            client
                .request(Uuid::nil(), Uuid::nil(), Command::LoadTaskState)
                .is_err()
        );
        assert_eq!(revisions.recv_timeout(Duration::from_secs(5)).unwrap(), 0);
        assert_eq!(client.take_resync_sessions(), HashSet::from([id]));
        done.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn acknowledged_controls_stay_ordered_and_return_rejection_without_turn_end() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
            let mut ws = tungstenite::accept(tcp).unwrap();
            ws.read().unwrap();
            write_json(
                &mut ws,
                &json!({"type":"hello","protocolVersion":9,"daemonVersion":"test"}),
            )
            .unwrap();
            let mut ids = Vec::new();
            for kind in ["prompt", "cancel"] {
                let req: serde_json::Value =
                    serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
                assert_eq!(req["command"]["type"], kind);
                assert_ne!(req["requestId"], Uuid::nil().to_string());
                ids.push(req["requestId"].clone());
            }
            write_json(
                &mut ws,
                &json!({"type":"response","requestId":ids[1],
                "outcome":{"status":"ok","payload":{"type":"ack"}}}),
            )
            .unwrap();
            write_json(
                &mut ws,
                &json!({"type":"response","requestId":ids[0],
                "outcome":{"status":"error","error":{"message":"busy"}}}),
            )
            .unwrap();
        });
        let client = DaemonClient::connect(&address, "test-token".into()).unwrap();
        let id = Uuid::new_v4();
        let prompt = client
            .request_control(
                id,
                id,
                Command::Prompt {
                    context: None,
                    prompt: "hello".into(),
                    turn_id: Some(id),
                    message_id: Some(id),
                },
            )
            .unwrap();
        let cancel = client.request_control(id, id, Command::Cancel).unwrap();
        server.join().unwrap();
        smol::block_on(cancel).unwrap();
        let error = smol::block_on(prompt).unwrap_err();
        assert_eq!(error.to_string(), "busy");
        assert!(DaemonClient::rejected_reply(&error));
        assert!(!DaemonClient::rejected_reply(
            &MissingReply("offline".into()).into()
        ));
        assert!(client.inner.pending.lock().is_empty());
    }

    #[test]
    fn snapshot_holds_live_events_and_drops_already_committed_deltas() {
        let client = DaemonClient::offline();
        let id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        client.restore_resync_sessions(HashSet::from([id]));
        client.take_resync_sessions();
        client.inner.pending_events.lock().insert(
            (id, id),
            (1..=3)
                .map(|sequence| SequencedEvent {
                    session_id: id,
                    runtime_id: id,
                    epoch,
                    sequence,
                    event: launcher_protocol::WireDriverEvent::new("textDelta", json!("fragment")),
                })
                .collect(),
        );
        assert!(client.subscribe(id, id).try_recv().is_err());
        client.finish_snapshot(
            id,
            Some(launcher_protocol::model::RuntimeEventCursor {
                runtime_id: id,
                epoch,
                sequence: 2,
            }),
        );
        let rx = client.subscribe(id, id);
        assert_eq!(rx.try_recv().unwrap().sequence, 3);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn dropping_a_preparation_leaves_the_installed_runtime_subscribed() {
        let client = DaemonClient::offline();
        client.inner.disconnected.store(false, Ordering::Release);
        let key = (Uuid::new_v4(), Uuid::new_v4());
        let installed = client.subscribe_runtime(key.0, key.1);
        let prepared = client.subscribe_runtime(key.0, key.1);
        let send = |sequence| {
            client
                .inner
                .sessions
                .lock()
                .get(&key)
                .unwrap()
                .deliver(SequencedEvent {
                    session_id: key.0,
                    runtime_id: key.1,
                    epoch: Uuid::new_v4(),
                    sequence,
                    event: launcher_protocol::WireDriverEvent::new("textDelta", json!("output")),
                })
                .unwrap();
        };
        send(1);
        assert_eq!(prepared.events().try_recv().unwrap().sequence, 1);
        assert_eq!(installed.events().try_recv().unwrap().sequence, 1);
        drop(prepared);
        send(2);
        assert_eq!(installed.events().try_recv().unwrap().sequence, 2);
        drop(installed);
        assert!(!client.inner.sessions.lock().contains_key(&key));
    }

    #[test]
    fn snapshot_keeps_background_frames_and_the_exit_that_detaches_the_provider() {
        let client = DaemonClient::offline();
        let session = Uuid::new_v4();
        let runtime = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let (sender, received) = unbounded();
        client.inner.sessions.lock().insert(
            (session, runtime),
            RuntimeListeners(vec![(Uuid::nil(), sender)]),
        );
        client.restore_resync_sessions(HashSet::from([session]));
        client.take_resync_sessions();
        let frames = ["backgroundWork", "textDelta", "processExited"]
            .into_iter()
            .enumerate()
            .map(|(i, kind)| SequencedEvent {
                session_id: session,
                runtime_id: runtime,
                epoch,
                sequence: i as u64 + 1,
                event: launcher_protocol::WireDriverEvent::new(kind, json!(null)),
            })
            .collect();
        client
            .inner
            .pending_events
            .lock()
            .insert((session, runtime), frames);
        client.finish_snapshot(
            session,
            Some(launcher_protocol::model::RuntimeEventCursor {
                runtime_id: runtime,
                epoch,
                sequence: 3,
            }),
        );
        assert_eq!(received.try_recv().unwrap().event.kind, "backgroundWork");
        assert_eq!(received.try_recv().unwrap().event.kind, "processExited");
        assert!(received.is_empty());
        assert!(client.last_sequences().is_empty());
    }

    #[test]
    fn resumed_subscription_starts_after_the_installed_snapshot() {
        let client = DaemonClient::offline();
        let session = Uuid::new_v4();
        let runtime = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let (sender, _received) = unbounded();
        client.inner.sessions.lock().insert(
            (session, runtime),
            RuntimeListeners(vec![(Uuid::nil(), sender)]),
        );
        client.restore_resync_sessions(HashSet::from([session]));
        client.take_resync_sessions();
        client.finish_snapshot(
            session,
            Some(launcher_protocol::model::RuntimeEventCursor {
                runtime_id: runtime,
                epoch,
                sequence: 42,
            }),
        );
        // A second disconnect can happen before the next provider frame.
        let resume = client.last_sequences();
        assert_eq!(resume.len(), 1);
        assert_eq!(resume[0].sequence, 42);
    }

    #[test]
    fn reassembles_only_ordered_requested_response_chunks_on_one_connection() {
        let client = DaemonClient::offline();
        let inner = &client.inner;
        let id = Uuid::new_v4();
        let (sender, rx) = bounded(1);
        let begin = || {
            inner.pending.lock().insert(
                id,
                PendingResponse {
                    progress: None,
                    sender: ReplySink::Request(sender.clone()),
                    parts: Vec::new(),
                    bytes: 0,
                },
            );
        };
        let body = json!({"type":"response","requestId":id,"outcome":{"status":"ok","payload":{"type":"ack"}}}).to_string();
        receive_chunk(inner, id, 0, false, body.clone());
        assert!(inner.pending.lock().is_empty());
        begin();
        receive_chunk(inner, id, 0, false, body[..40].into());
        assert!(rx.try_recv().is_err());
        receive_chunk(inner, id, 1, true, body[40..].into());
        assert!(matches!(rx.try_recv(), Ok(Ok(ResponsePayload::Ack))));
        for (index, data) in [
            (1, body.clone()),
            (0, body.replace(&id.to_string(), &Uuid::nil().to_string())),
            (0, json!({"type":"shuttingDown"}).to_string()),
            (0, "x".repeat(MAX_CHUNK_BYTES + 1)),
        ] {
            begin();
            receive_chunk(inner, id, index, true, data);
            assert!(matches!(rx.try_recv(), Ok(Err(_))));
            assert!(inner.pending.lock().is_empty());
        }
    }

    #[test]
    fn pinned_resume_does_not_send_cursors_to_a_different_store() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let store = Uuid::new_v4();
        let server = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut ws = tungstenite::accept(tcp).unwrap();
            let hello: serde_json::Value =
                serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(hello["expectedStoreId"], json!(store));
            assert_eq!(hello["resumeFrom"], json!([]));
            assert_eq!(hello["resumePages"], 1);
            write_json(
                &mut ws,
                &json!({"type":"hello","protocolVersion":9,"daemonVersion":"test",
                    "storeId":Uuid::new_v4(),"capabilities":["pagedResume"]}),
            )
            .unwrap();
            assert!(matches!(ws.read(), Err(_) | Ok(Message::Close(_))));
        });
        let cursor = ReplayCursor {
            session_id: Uuid::new_v4(),
            runtime_id: Uuid::new_v4(),
            epoch: Uuid::new_v4(),
            sequence: 7,
        };
        let error = DaemonClient::connect_with_pins(
            &address,
            "test".into(),
            vec![cursor],
            None,
            Some(store),
        )
        .err()
        .unwrap();
        assert_eq!(error.downcast_ref(), Some(&ProbeError::StoreMismatch));
        server.join().unwrap();
    }

    #[test]
    fn resync_forgets_only_the_affected_cursor_and_buffered_events() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let session = Uuid::new_v4();
        let other = Uuid::new_v4();
        let runtime = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let server = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut ws = tungstenite::accept(tcp).unwrap();
            let hello = ws.read().unwrap();
            let parsed: serde_json::Value = serde_json::from_str(hello.to_text().unwrap()).unwrap();
            assert_eq!(parsed["supportsResync"], true);
            assert_eq!(parsed["supportsChunks"], true);
            assert_eq!(parsed["supportsProviderReceipts"], true);
            write_json(
                &mut ws,
                &json!({"type":"hello","protocolVersion":9,"daemonVersion":"test","epoch":epoch}),
            )
            .unwrap();
            for id in [session, other] {
                write_json(
                    &mut ws,
                    &json!({"type":"event","sessionId":id,"runtimeId":runtime,
                    "epoch":epoch,"sequence":9,"event":{"kind":"textDelta","payload":"delta"}}),
                )
                .unwrap();
            }
            write_json(
                &mut ws,
                &json!({"type":"resyncRequired","sessionIds":[session]}),
            )
            .unwrap();
            write_json(&mut ws, &json!({"type":"shuttingDown"})).unwrap();
        });
        let client = DaemonClient::connect(&address, "test-token".into()).unwrap();
        server.join().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !client.is_disconnected() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(client.is_disconnected());
        assert_eq!(client.take_resync_sessions(), HashSet::from([session]));
        assert!(client.subscribe(session, runtime).try_recv().is_err());
        assert_eq!(
            client
                .subscribe(other, runtime)
                .try_recv()
                .unwrap()
                .sequence,
            9
        );
        client.unsubscribe(other, runtime);
        let remaining = client.last_sequences();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].session_id, other);
    }

    #[test]
    fn last_handle_drains_queued_notifications_then_closes_only_its_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut ws = tungstenite::accept(tcp).unwrap();
            assert!(matches!(ws.read(), Ok(Message::Text(_))));
            write_json(
                &mut ws,
                &json!({"type": "hello", "protocolVersion": 9, "daemonVersion": "0.1.0"}),
            )
            .unwrap();
            let notification = ws.read().unwrap();
            assert!(matches!(
                serde_json::from_str::<ClientMessage>(notification.to_text().unwrap()),
                Ok(ClientMessage::Request(Request { request_id, .. })) if request_id.is_nil()
            ));
            assert!(matches!(ws.read(), Ok(Message::Close(_))));
        });
        let first = DaemonClient::connect(&address, "test-token".into()).unwrap();
        let last = first.clone();
        drop(first);
        // Simulate an RPC whose waiter timed out while it was in the
        // outgoing queue. Only the following notification may reach the peer.
        last.outgoing
            .try_send(ClientMessage::Request(Request {
                request_id: Uuid::new_v4(),
                session_id: Uuid::nil(),
                runtime_id: Uuid::nil(),
                command: Command::ApplyComposerDraftChanges { changes: vec![] },
            }))
            .unwrap();
        last.notify(Uuid::nil(), Uuid::nil(), Command::GetSettings)
            .unwrap();
        drop(last);
        server.join().unwrap();
    }

    #[test]
    fn probe_checks_the_destination_before_reading_a_token() {
        for (address, expected) in [
            ("127.0.0.1:3001", "ws://127.0.0.1:3001/v1"),
            ("[::1]:34123", "ws://[::1]:34123/v1"),
            ("ws://localhost:123/v1", "ws://localhost:123/v1"),
            ("wss://server.example/", "wss://server.example/v1"),
            ("wss://server.example:443/v1", "wss://server.example/v1"),
        ] {
            assert_eq!(probe_url(address).unwrap().as_str(), expected);
        }
        for address in [
            "",
            "http://localhost",
            "https://server.example",
            "server.example:123",
            "ws://192.168.1.2:123",
            "ws://0.0.0.0:123",
            "ws://localhost.example:123",
            "ws://localhost:0",
            "ws://localhost:",
            "wss://server.example/manage/v1",
            "wss://server.example/?secret",
            "wss://user:secret@server.example",
            "wss://server.example/#secret",
            "wss://server.example\\path",
            "wss://",
        ] {
            assert_eq!(
                DaemonClient::validate_address(address),
                Err(ProbeError::InvalidAddress)
            );
        }
    }

    fn probe_reply(reply: serde_json::Value) -> Result<DaemonInfo, ProbeError> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut ws = tungstenite::accept(tcp).unwrap();
            let message = ws.read().unwrap();
            let hello: serde_json::Value =
                serde_json::from_str(message.to_text().unwrap()).unwrap();
            assert_eq!(hello["type"], "hello");
            assert_eq!(hello["probeOnly"], true);
            assert_eq!(hello["protocolVersion"], 9);
            assert_eq!(hello["token"], "test-token");
            assert_eq!(hello["resumeFrom"], json!([]));
            write_json(&mut ws, &reply).unwrap();
            assert!(matches!(ws.read(), Ok(Message::Close(_))));
        });
        let result = DaemonClient::probe(&address, "test-token", Duration::from_secs(3));
        server.join().unwrap();
        result
    }

    #[test]
    fn probe_only_reads_hello_and_never_infers_a_release_from_legacy_version() {
        let info = probe_reply(json!({
            "type": "hello", "protocolVersion": 9, "daemonVersion": "0.1.0",
            "rememberedSession": "private-ticket", "futureField": {"ok": true}
        }))
        .unwrap();
        assert_eq!(info.daemon_version, "0.1.0");
        assert_eq!(info.store_id, None);
        assert_eq!(info.release_version, None);
        assert!(
            info.epoch.is_none() && info.build_id.is_none() && info.installation_kind.is_none()
        );
        assert!(info.capabilities.is_empty());
        assert!(
            !serde_json::to_string(&info)
                .unwrap()
                .contains("private-ticket")
        );
    }

    #[test]
    fn probe_reports_failures_without_copying_remote_text() {
        for (reply, error) in [
            (
                json!({"type": "rejected", "message": "authentication failed: test-token"}),
                ProbeError::Authentication,
            ),
            (
                json!({"type": "rejected", "message": "protocol 9 is unsupported; expected 10"}),
                ProbeError::Protocol,
            ),
            (
                json!({"type": "hello", "protocolVersion": 10, "daemonVersion": "v10"}),
                ProbeError::Protocol,
            ),
            (
                json!({"type": "hello", "protocolVersion": 9}),
                ProbeError::InvalidResponse,
            ),
            (
                json!({"type": "hello", "protocolVersion": 9, "daemonVersion":"v9", "storeId":Uuid::nil()}),
                ProbeError::InvalidResponse,
            ),
            (json!({"type": "shuttingDown"}), ProbeError::InvalidResponse),
        ] {
            assert_eq!(probe_reply(reply), Err(error));
            assert!(!error.to_string().contains("test-token"));
        }
    }

    #[test]
    fn missing_service_endpoint_is_not_a_management_status() {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut buf = [0u8; 1024];
            assert!(tcp.read(&mut buf).unwrap() > 0);
            tcp.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        assert_eq!(
            DaemonClient::probe(&address, "test-token", Duration::from_secs(3)),
            Err(ProbeError::Connection)
        );
        server.join().unwrap();
    }

    #[test]
    fn probe_times_out_during_the_websocket_upgrade() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let started = Instant::now();
        let result = DaemonClient::probe(&address, "test-token", Duration::from_millis(100));
        assert_eq!(result, Err(ProbeError::Timeout));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn probe_does_not_send_a_token_to_a_plaintext_server_over_wss() {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("wss://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut bytes = [0; 4096];
            let n = tcp.read(&mut bytes).unwrap();
            if n > 0 {
                assert_eq!(bytes[0], 0x16, "expected a TLS handshake");
                assert!(!String::from_utf8_lossy(&bytes[..n]).contains("test-token"));
                let _ = tcp.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            }
        });
        assert_eq!(
            DaemonClient::probe(&url, "test-token", Duration::from_secs(5)),
            Err(ProbeError::Connection)
        );
        server.join().unwrap();
    }
}
