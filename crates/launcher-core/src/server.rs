mod computer_access;
mod dispatch;
mod preview;

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context as _, bail};
use dispatch::RequestDispatcher;
use launcher_diagnostics::Event as Diagnostic;
use launcher_protocol::MAX_HANDSHAKE_MESSAGE_BYTES;
use launcher_transport::{Connection, Event};
use parking_lot::Mutex;
use subtle::ConstantTimeEq as _;
use tungstenite::handshake::server::{
    ErrorResponse, Request as HandshakeRequest, Response as HandshakeResponse,
};
use tungstenite::http::{StatusCode, header::ORIGIN};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Message, Utf8Bytes, WebSocket, accept_hdr_with_config};
use uuid::Uuid;

use crate::model::{AgentSession, Project, ProviderKind, SessionStatus};
use crate::protocol::MAX_WIRE_MESSAGE_BYTES;
use crate::protocol::{
    ClientMessage, Command, PROTOCOL_VERSION, ReplayCursor, Request, ResponseOutcome,
    ResponsePayload, RpcError, SequencedEvent, ServerMessage, WireDriverEvent,
};

// The listener polls the external shutdown flag. Connections sleep
// until socket I/O, an outbound message or closure of their queue wakes them.
const SHUTDOWN_CHECK_INTERVAL: Duration = Duration::from_millis(100);
// The desktop can force-stop its child after one second. Leave time for
// the 300ms socket grace, listener poll, and 250ms PTY shutdown grace.
const SHUTDOWN_SAVE_GRACE: Duration = Duration::from_millis(250);

const MAX_CONNECTIONS: usize = 64;
// Match the native client's pre-subscription event window. Byte limits apply
// independently, so a few large payloads cannot exhaust a small host.
const MAX_REPLAY_EVENTS_PER_RUNTIME: usize = 4096;
const MAX_REPLAY_BYTES_PER_RUNTIME: usize = 8 * 1024 * 1024;
const MAX_REPLAY_BYTES: usize = 32 * 1024 * 1024;
const MAX_QUEUED_MESSAGES_PER_SUBSCRIBER: usize = 16384;
const MAX_QUEUED_BYTES_PER_SUBSCRIBER: usize = 64 * 1024 * 1024;
// Keep the rest of the RPC socket usable during a large PTY burst. Charging
// for each frame also bounds the queue to fewer than 1024 tiny terminal reads.
const TERMINAL_QUEUE_BUDGET: usize = 2 * 1024 * 1024;
const TERMINAL_FRAME_CHARGE: usize = 2048;
const MAX_CACHED_RESPONSES: usize = 2048;
/// Responses are cached by request id so a client that missed a reply can
/// fetch it after reconnecting. Caching is bounded by bytes as well as count:
/// outcomes such as a hydrated session can be megabytes, and a count-only cap
/// would let a handful of them pin hundreds of megabytes in the daemon.
const MAX_CACHED_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const NATIVE_CLIENT_HEADER: &str = "x-launcher-client";
const NATIVE_CLIENT_HEADER_VALUE: &str = "native";

// No Debug implementation. The supervisor key is never logged.
#[derive(Clone, Default)]
pub struct ServerOptions {
    /// Only the running executable knows its release and installation mode.
    pub identity: Option<launcher_protocol::DaemonIdentity>,
    /// Browser WebSocket handshakes carry an Origin header. Most native clients
    /// do not; React Native does and identifies itself with `x-launcher-client`.
    /// An empty set therefore still permits native clients only.
    pub allowed_origins: HashSet<String>,
    pub web_ui: Option<Arc<crate::WebUi>>,
    /// Legacy in-process test backends only. Deployed daemons always reject
    /// Shutdown sent over an ordinary authenticated business connection.
    pub allow_shutdown: bool,
    /// Private credential supplied by the process supervising this exact child.
    pub desktop_control: Option<Uuid>,
    /// Enable the daemon's periodic background quota collector. Real daemon
    /// processes turn this on; unit tests leave it off so they never probe
    /// real provider accounts or keychains.
    pub enable_background_quota: bool,
}

/// Callback given to a [`Backend`] so daemon-side quota updates (scheduler,
/// manual probes, or live driver notifications) can fan out to all clients.
pub type QuotaNotifier = Arc<dyn Fn(ProviderKind) + Send + Sync>;

// The acceptor never owns a live connection. Retain weak references to the
// sockets used for readiness so shutdown can also interrupt an incomplete
// handshake or a stalled write, even before a subscription exists.
#[derive(Default)]
struct ActiveConnections(Vec<Weak<TcpStream>>);

impl ActiveConnections {
    fn register(&mut self, stream: &TcpStream) -> io::Result<Option<Arc<TcpStream>>> {
        self.0.retain(|tcp| tcp.strong_count() != 0);
        if self.0.len() >= MAX_CONNECTIONS {
            return Ok(None);
        }
        let tcp = Arc::new(stream.try_clone()?);
        self.0.push(Arc::downgrade(&tcp));
        Ok(Some(tcp))
    }
}

impl Drop for ActiveConnections {
    fn drop(&mut self) {
        for tcp in self.0.iter().filter_map(Weak::upgrade) {
            let _ = tcp.shutdown(Shutdown::Both);
        }
    }
}

pub trait Backend: Send + Sync + 'static {
    fn handle(&self, request: Request, events: EventSink) -> anyhow::Result<ResponsePayload>;

    /// Stable across worker restarts for backends with a persistent task database.
    fn store_id(&self) -> Option<Uuid> {
        None
    }

    /// The built-in backend switches the replay journal under its session
    /// gate. Other backends may emit immediately from handle(Start).
    fn computer_host(&self) -> Option<Uuid> {
        None
    }

    fn manages_runtime_start(&self) -> bool {
        false
    }

    /// Register the server's quota broadcast callback and optionally start the
    /// daemon-owned background quota collector until `shutdown` is signalled.
    fn start_background_tasks(
        &self,
        _notify_quota: QuotaNotifier,
        _shutdown: Arc<AtomicBool>,
        _enable_quota_scheduler: bool,
    ) {
    }

    fn sweep_assets(&self) {}

    /// Called with request admission closed. Only return categories and counts.
    fn maintenance_blockers(&self) -> Vec<(&'static str, usize)> {
        Vec::new()
    }

    fn shutdown(&self) {}
}

#[derive(Clone)]
pub struct EventSink {
    observed: Weak<Mutex<QueueObservations>>,
    subscriber_id: Option<u64>,
    is_prompt_request: bool,
    session_id: Uuid,
    runtime_id: Uuid,
    hub: Arc<Hub>,
}

/// Track IDs, cursors and file digests, never text. Losing an observation only makes a legacy edit
/// more conservative. A background runtime cannot keep a disconnected
/// subscriber or its observation window alive.
#[derive(Default)]
struct QueueObservations {
    transfers: Arc<crate::attachments::TransferSession>,
    sessions: HashMap<Uuid, ObservedQueue>,
    ids: usize,
    files: HashMap<std::path::PathBuf, String>,
    settings: Option<launcher_protocol::DaemonSettings>,
}

type ObservedQueue = (Vec<Uuid>, Option<crate::daemon::QueueVersion>);

/// Retire a failed generation, including when a worker unwinds. Errors
/// before the switch must never retire the previous generation.
pub(crate) struct RuntimeStart(Option<EventSink>);

impl RuntimeStart {
    pub(crate) fn commit(mut self) {
        self.0 = None;
    }
}

impl Drop for RuntimeStart {
    fn drop(&mut self) {
        if let Some(sink) = &self.0 {
            sink.hub.end_runtime(sink.session_id, Some(sink.runtime_id));
        }
    }
}

impl QueueObservations {
    fn record(
        &mut self,
        session: Uuid,
        ids: Vec<Uuid>,
        version: Option<crate::daemon::QueueVersion>,
    ) {
        const MAX_IDS: usize = 4096;
        if let Some((old, _)) = self.sessions.remove(&session) {
            self.ids -= old.len();
        }
        if ids.is_empty() || ids.len() > MAX_IDS {
            return;
        }
        if self.ids + ids.len() > MAX_IDS {
            self.sessions.clear();
            self.ids = 0;
        }
        self.ids += ids.len();
        self.sessions.insert(session, (ids, version));
    }
}

#[cfg(test)]
pub(crate) fn fixture_sink(session: Uuid, runtime: Uuid) -> EventSink {
    let hub = Arc::new(Hub::default());
    hub.begin_runtime(session, runtime, None);
    hub.event_sink(session, runtime)
}

impl EventSink {
    pub(crate) fn transfers(&self) -> anyhow::Result<Arc<crate::attachments::TransferSession>> {
        let window = self
            .observed
            .upgrade()
            .context("transfer connection closed")?;
        Ok(window.lock().transfers.clone())
    }

    pub(crate) fn begin_runtime(&self) -> RuntimeStart {
        self.hub
            .begin_runtime(self.session_id, self.runtime_id, self.subscriber_id);
        RuntimeStart(Some(self.clone()))
    }

    pub(crate) fn update_progress(
        &self,
        request_id: Uuid,
        stage: launcher_protocol::ProviderUpdateStage,
    ) {
        // Never broadcast transient request state to older clients or journal
        // it in the chat stream.
        let Some(id) = self.subscriber_id else { return };
        let message = ServerMessage::ProviderUpdateProgress { request_id, stage };
        if let Some(outgoing) = self.hub.state.lock().subscribers.get(&id) {
            outgoing.enqueue(
                serde_json::to_string(&message)
                    .expect("provider update progress")
                    .into(),
            );
        }
    }

    pub(crate) fn workspace_flags_changed(&self) {
        // A provider completion has no originating reader to exclude.
        self.hub.settings_changed(None);
    }

    pub(crate) fn observed_settings(&self) -> Option<launcher_protocol::DaemonSettings> {
        self.observed.upgrade()?.lock().settings.clone()
    }

    pub(crate) fn remember_settings(&self, snapshot: &launcher_protocol::DaemonSettings) {
        if let Some(window) = self.observed.upgrade() {
            window.lock().settings = Some(snapshot.clone());
        }
    }

    pub(crate) fn observed_queue(&self, session: Uuid) -> ObservedQueue {
        self.observed
            .upgrade()
            .and_then(|window| window.lock().sessions.get(&session).cloned())
            .unwrap_or_default()
    }

    pub(crate) fn remember_queue(
        &self,
        session: Uuid,
        ids: Vec<Uuid>,
        version: Option<crate::daemon::QueueVersion>,
    ) {
        if let Some(window) = self.observed.upgrade() {
            window.lock().record(session, ids, version);
        }
    }

    // Pre-version clients can only edit files read on this connection. A
    // reconnect or eviction must require a fresh read, never a blind write.
    pub(crate) fn observed_file_version(&self, path: &std::path::Path) -> Option<String> {
        self.observed
            .upgrade()
            .and_then(|window| window.lock().files.get(path).cloned())
    }

    pub(crate) fn remember_file_version(&self, path: std::path::PathBuf, version: &str) {
        if let Some(window) = self.observed.upgrade() {
            let mut window = window.lock();
            if window.files.len() >= 256 && !window.files.contains_key(&path) {
                window.files.clear();
            }
            window.files.insert(path, version.to_owned());
        }
    }

    pub(crate) fn claim_prompt_owner(&self) {
        // Offline submissions reuse the Start sink. Its subscriber may
        // still be watching, but it never accepted ownership of this turn.
        if self.is_prompt_request
            && let Some(owner) = self.subscriber_id
        {
            let mut state = self.hub.state.lock();
            if state.active_runtimes.get(&self.session_id) == Some(&self.runtime_id) {
                // Only legacy submitters own an automatic queue consumer.
                // A modern prompt also releases any previous legacy owner.
                if state
                    .subscribers
                    .get(&owner)
                    .is_some_and(|peer| !peer.daemon_runtime)
                {
                    state
                        .prompt_owners
                        .insert(self.session_id, (self.runtime_id, owner));
                } else {
                    state.prompt_owners.remove(&self.session_id);
                }
            }
        }
    }

    /// Keep session ownership separate from global socket subscriptions.
    /// Attach and send both count as observing a particular runtime.
    pub(crate) fn update_observers(&self, peers: &mut HashSet<u64>, register: bool) {
        let state = self.hub.state.lock();
        peers.retain(|peer| state.subscribers.contains_key(peer));
        if register && let Some(peer) = self.subscriber_id {
            peers.insert(peer);
        }
    }

    pub(crate) fn can_resume_queue(&self) -> bool {
        let state = self.hub.state.lock();
        // Disconnecting every client during shutdown must not start another
        // provider turn while accepted writes are still being committed.
        !self.hub.shutdown.load(Ordering::Acquire)
            && !state
                .prompt_owners
                .get(&self.session_id)
                .is_some_and(|(runtime, owner)| {
                    *runtime == self.runtime_id && state.subscribers.contains_key(owner)
                })
    }

    pub(crate) fn attachment_cursor(
        &self,
        runtime_id: Uuid,
    ) -> Option<crate::model::RuntimeEventCursor> {
        let state = self.hub.state.lock();
        (state.active_runtimes.get(&self.session_id) == Some(&runtime_id)).then(|| {
            crate::model::RuntimeEventCursor {
                runtime_id,
                epoch: self.hub.epoch,
                sequence: state
                    .next_sequences
                    .get(&(self.session_id, runtime_id))
                    .copied()
                    .unwrap_or_default(),
            }
        })
    }

    pub(crate) fn next_cursor(&self) -> Option<crate::model::RuntimeEventCursor> {
        let mut cursor = self.attachment_cursor(self.runtime_id)?;
        cursor.sequence = cursor.sequence.saturating_add(1);
        Some(cursor)
    }

    pub fn send(&self, event: WireDriverEvent) -> anyhow::Result<()> {
        self.hub.emit(self.session_id, self.runtime_id, event)
    }

    /// A terminal attachment belongs to an authenticated connection, never
    /// to a client-supplied id. Do not route it through the chat journal.
    pub(crate) fn terminal_peer(&self) -> anyhow::Result<TerminalPeer> {
        let id = self
            .subscriber_id
            .context("terminal requires a connection")?;
        let outgoing = self
            .hub
            .state
            .lock()
            .subscribers
            .get(&id)
            .cloned()
            .context("terminal connection is closed")?;
        Ok(TerminalPeer {
            id,
            epoch: self.hub.epoch,
            outgoing,
        })
    }
}

#[derive(Clone)]
pub(crate) struct TerminalPeer {
    pub id: u64,
    epoch: Uuid,
    outgoing: Outbox,
}

impl TerminalPeer {
    pub fn connected(&self) -> bool {
        !self.outgoing.messages.is_closed()
    }

    pub fn encode(
        &self,
        session_id: Uuid,
        runtime_id: Uuid,
        sequence: u64,
        event: WireDriverEvent,
    ) -> Utf8Bytes {
        serde_json::to_string(&ServerMessage::Event(SequencedEvent {
            session_id,
            runtime_id,
            sequence,
            event,
            epoch: self.epoch,
        }))
        .expect("terminal event")
        .into()
    }

    pub fn enqueue(&self, text: Utf8Bytes) -> bool {
        self.outgoing.enqueue(text)
    }

    pub fn enqueue_output(&self, text: Utf8Bytes) -> bool {
        let charge = text.len() + TERMINAL_FRAME_CHARGE;
        let counter = &self.outgoing.terminal_bytes;
        if counter.fetch_add(charge, Ordering::Relaxed) + charge > TERMINAL_QUEUE_BUDGET {
            counter.fetch_sub(charge, Ordering::Relaxed);
            return false;
        }
        self.outgoing
            .enqueue_reserved(text, None, Some(counter.clone()))
    }
}

// Utf8Bytes shares the encoded payload across live fan-out and replay. The
// journal and each client's live queue have independent retention budgets.
#[derive(Clone)]
struct Outbox {
    connection: Option<Uuid>,
    observed: Arc<Mutex<QueueObservations>>,
    resumable: bool,
    chunks: bool,
    provider_receipts: bool,
    daemon_runtime: bool,
    computer_host: bool,
    computer_access: bool,
    computer_previews: HashSet<(Uuid, Uuid)>,
    messages: smol::channel::Sender<QueuedFrame>,
    bytes: Arc<AtomicUsize>,
    terminal_bytes: Arc<AtomicUsize>,
}

struct QueuedFrame {
    chunk: Option<(Uuid, u32, usize)>,
    text: Utf8Bytes,
    live_bytes: Option<Arc<AtomicUsize>>,
    terminal_bytes: Option<Arc<AtomicUsize>>,
}

impl Drop for QueuedFrame {
    fn drop(&mut self) {
        if let Some(bytes) = &self.live_bytes {
            bytes.fetch_sub(self.text.len(), Ordering::Relaxed);
        }
        if let Some(bytes) = &self.terminal_bytes {
            bytes.fetch_sub(self.text.len() + TERMINAL_FRAME_CHARGE, Ordering::Relaxed);
        }
    }
}

impl Outbox {
    fn bounded(capacity: usize) -> (Self, smol::channel::Receiver<QueuedFrame>) {
        let (messages, rx) = smol::channel::bounded(capacity);
        (
            Self {
                connection: None,
                observed: Arc::default(),
                resumable: false,
                chunks: false,
                provider_receipts: false,
                daemon_runtime: false,
                computer_host: false,
                computer_access: false,
                computer_previews: HashSet::new(),
                messages,
                bytes: Arc::default(),
                terminal_bytes: Arc::default(),
            },
            rx,
        )
    }

    fn diagnostic(&self, name: &'static str) -> Diagnostic {
        let mut event = Diagnostic::new(name);
        event.connection = self.connection;
        event
    }

    // Keep just enough context to report an outcome after the backend
    // consumes the request, including when a worker panics.
    fn request_diagnostic(&self, request: &Request) -> impl Fn(&'static str) -> Diagnostic + use<> {
        let session = request.command.diagnostic_session(request.session_id);
        let runtime = request.runtime_id;
        let connection = self.connection;
        let id = request.request_id;
        let operation = request.command.operation_name();
        let turn = request.command.turn_id();
        move |name| {
            let mut event = Diagnostic::scoped(name, session, runtime);
            event.connection = connection;
            event.request = (!id.is_nil()).then_some(id);
            event.operation = Some(operation);
            event.turn = turn;
            event
        }
    }

    fn enqueue(&self, text: Utf8Bytes) -> bool {
        self.enqueue_frame(text, None)
    }

    fn enqueue_frame(&self, text: Utf8Bytes, request_id: Option<Uuid>) -> bool {
        self.enqueue_reserved(text, request_id, None)
    }

    fn enqueue_reserved(
        &self,
        text: Utf8Bytes,
        request_id: Option<Uuid>,
        terminal_bytes: Option<Arc<AtomicUsize>>,
    ) -> bool {
        let frame = QueuedFrame {
            chunk: request_id.map(|id| (id, 0, 0)),
            text,
            live_bytes: Some(self.bytes.clone()),
            terminal_bytes,
        };
        let size = frame.text.len();
        let prior = self.bytes.fetch_add(size, Ordering::Relaxed);
        let bytes_exceeded = prior + size > MAX_QUEUED_BYTES_PER_SUBSCRIBER;
        if bytes_exceeded || self.messages.try_send(frame).is_err() {
            if self.messages.close() {
                let mut event = self.diagnostic("connection.outbox_overflow");
                event.cause = Some(if bytes_exceeded {
                    "byte_limit"
                } else {
                    "queue_full"
                });
                event.output_bytes = Some((prior + size) as u64);
                event.count = Some(self.messages.len());
                event.warn();
            }
            return false;
        }
        true
    }
}

type RuntimeKey = (Uuid, Uuid);

struct ReplayEntry {
    order: u64,
    sequence: u64,
    frame: EventFrame,
}

/// Encode once for fan-out and replay. Ordinary deltas have a single
/// representation and do not pay for a second serialization or allocation.
struct EventFrame {
    text: Utf8Bytes,
    legacy: Option<Box<Utf8Bytes>>,
}

impl EventFrame {
    fn encode(event: SequencedEvent) -> anyhow::Result<Self> {
        let receipt = matches!(
            event.event.kind.as_str(),
            "requestResolved" | "steerReceipt" | "steerUnconfirmed" | "accessModeAdjusted"
        );
        let mut message = ServerMessage::Event(event);
        let text = serde_json::to_string(&message)?.into();
        // Pre-receipt v9 clients turn unknown kinds into driver errors. An
        // empty background output delta is ignored even during reasoning.
        // Text deltas would finish reasoning and create a transcript row.
        let legacy = if receipt && let ServerMessage::Event(frame) = &mut message {
            frame.event = WireDriverEvent::new(
                "backgroundWork",
                serde_json::json!({
                    "type": "outputDelta",
                    "key": {"kind": "process", "providerId": ""},
                    "delta": ""
                }),
            );
            Some(Box::new(serde_json::to_string(&message)?.into()))
        } else {
            None
        };
        Ok(Self { text, legacy })
    }

    fn for_peer(&self, provider_receipts: bool) -> Utf8Bytes {
        if !provider_receipts && let Some(legacy) = self.legacy.as_deref() {
            return legacy.clone();
        }
        self.text.clone()
    }
}

impl ReplayEntry {
    fn size(&self) -> usize {
        self.frame.text.len()
            + size_of::<Self>()
            + self
                .frame
                .legacy
                .as_ref()
                .map_or(0, |frame| size_of::<Utf8Bytes>() + frame.len())
    }
}

#[derive(Default)]
struct RuntimeJournal {
    entries: VecDeque<ReplayEntry>,
    bytes: usize,
    evicted_through: u64,
}

impl RuntimeJournal {
    fn evict_oldest(&mut self) -> usize {
        let entry = self.entries.pop_front().expect("non-empty journal");
        self.evicted_through = entry.sequence;
        self.bytes -= entry.size();
        if self.entries.capacity() > 64 && self.entries.len() < self.entries.capacity() / 4 {
            self.entries.shrink_to_fit();
        }
        entry.size()
    }
}

#[derive(Default)]
struct ReplayJournal {
    order: u64,
    bytes: usize,
    runtimes: HashMap<RuntimeKey, RuntimeJournal>,
}

impl ReplayJournal {
    fn remove(&mut self, key: RuntimeKey) {
        if let Some(runtime) = self.runtimes.remove(&key) {
            self.bytes -= runtime.bytes;
        }
    }

    fn push(&mut self, key: RuntimeKey, sequence: u64, frame: EventFrame) {
        self.order += 1;
        let entry = ReplayEntry {
            order: self.order,
            sequence,
            frame,
        };
        let runtime = self.runtimes.entry(key).or_default();
        runtime.bytes += entry.size();
        self.bytes += entry.size();
        runtime.entries.push_back(entry);
        while runtime.entries.len() > MAX_REPLAY_EVENTS_PER_RUNTIME
            || runtime.bytes > MAX_REPLAY_BYTES_PER_RUNTIME
        {
            self.bytes -= runtime.evict_oldest();
        }
        // Keep the most recent data across all active runtimes. A runtime
        // whose entire journal rolls off still records the missing boundary.
        while self.bytes > MAX_REPLAY_BYTES {
            let oldest = self
                .runtimes
                .values_mut()
                .filter(|runtime| !runtime.entries.is_empty())
                .min_by_key(|runtime| runtime.entries[0].order)
                .expect("non-zero journal size");
            self.bytes -= oldest.evict_oldest();
        }
    }
}

struct Subscription<'a> {
    hub: &'a Hub,
    id: u64,
}

impl Drop for Subscription<'_> {
    fn drop(&mut self) {
        if let Some(outgoing) = self.hub.state.lock().subscribers.remove(&self.id) {
            outgoing.messages.close();
        }
        if let Some(previews) = &self.hub.previews {
            previews.disconnect(self.id);
        }
    }
}

#[derive(Default)]
struct HubState {
    computer_invite: Option<(Uuid, std::time::Instant)>,
    next_subscriber_id: u64,
    task_state_revision: u64,
    settings_revision: u64,
    drafts_revision: u64,
    subscribers: HashMap<u64, Outbox>,
    active_runtimes: HashMap<Uuid, Uuid>,
    prompt_owners: HashMap<Uuid, (Uuid, u64)>,
    next_sequences: HashMap<(Uuid, Uuid), u64>,
    journal: ReplayJournal,
    responses: VecDeque<(ResponseKey, ResponseOutcome, usize)>,
    cached_response_bytes: usize,
    catalog_projects: HashMap<Uuid, ProjectCatalogEntry>,
    catalog_sessions: HashMap<Uuid, SessionCatalogEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ProjectCatalogEntry {
    name: String,
    path: std::path::PathBuf,
    created_at: u64,
}

impl From<&Project> for ProjectCatalogEntry {
    fn from(project: &Project) -> Self {
        Self {
            name: project.name.clone(),
            path: project.path.clone(),
            created_at: project.created_at,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct SessionCatalogEntry {
    title: String,
    auto_title: Option<String>,
    project_id: Uuid,
    workspace: crate::model::SessionWorkspace,
    provider: ProviderKind,
    model: Option<String>,
    runtime_mode: crate::model::RuntimeMode,
    reasoning_effort: Option<String>,
    service_tier: Option<String>,
    context_window: Option<String>,
    agent_preset: Option<String>,
    provider_cursor: Option<crate::model::ProviderResumeCursor>,
    thread_goal: Option<crate::model::ThreadGoal>,
    queued_message_ids: Vec<Uuid>,
    status: SessionStatus,
    created_at: u64,
    last_reply_at: Option<u64>,
}

impl From<&AgentSession> for SessionCatalogEntry {
    fn from(session: &AgentSession) -> Self {
        Self {
            title: session.title.clone(),
            auto_title: session.auto_title.clone(),
            project_id: session.project_id,
            workspace: session.workspace.clone(),
            provider: session.provider,
            model: session.model.clone(),
            runtime_mode: session.runtime_mode,
            reasoning_effort: session.reasoning_effort.clone(),
            service_tier: session.service_tier.clone(),
            context_window: session.context_window.clone(),
            agent_preset: session.agent_preset.clone(),
            provider_cursor: session.provider_cursor.clone(),
            thread_goal: session.thread_goal.clone(),
            queued_message_ids: session.queued_messages.iter().map(|m| m.id).collect(),
            status: session.status,
            created_at: session.created_at,
            last_reply_at: session.last_reply_at,
        }
    }
}

struct Hub {
    store_id: Option<Uuid>,
    previews: Option<preview::Service>,
    computer_host: Option<Uuid>,
    epoch: Uuid,
    shutdown: Arc<AtomicBool>,
    discovery_generation: AtomicUsize,
    state: Mutex<HubState>,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            store_id: None,
            epoch: Uuid::new_v4(),
            previews: None,
            computer_host: None,
            shutdown: Arc::default(),
            discovery_generation: AtomicUsize::default(),
            state: Mutex::new(HubState::default()),
        }
    }
}

impl Hub {
    fn event_sink(self: &Arc<Self>, session_id: Uuid, runtime_id: Uuid) -> EventSink {
        EventSink {
            observed: Weak::new(),
            subscriber_id: None,
            is_prompt_request: false,
            session_id,
            runtime_id,
            hub: self.clone(),
        }
    }

    fn begin_runtime(&self, session_id: Uuid, runtime_id: Uuid, provider_source: Option<u64>) {
        let mut state = self.state.lock();
        let previous = state.active_runtimes.insert(session_id, runtime_id);
        state.prompt_owners.remove(&session_id);
        for peer in state.subscribers.values_mut() {
            peer.computer_previews.retain(|(id, _)| *id != session_id);
        }
        // Once the generation changes, the old driver's eventual exit is
        // filtered out. Retire its attachment on other clients now so their
        // next prompt cannot go to a dead runtime. Terminals have no driver.
        if let (Some(source), Some(previous)) = (provider_source, previous)
            && previous != runtime_id
        {
            let sequence = state
                .next_sequences
                .get(&(session_id, previous))
                .copied()
                .unwrap_or_default()
                .saturating_add(1);
            let exit = ServerMessage::Event(SequencedEvent {
                session_id,
                runtime_id: previous,
                epoch: self.epoch,
                sequence,
                event: WireDriverEvent::new("processExited", serde_json::Value::Null),
            });
            Self::broadcast(&mut state, exit, Some(source));
        }
        state
            .next_sequences
            .retain(|(candidate, _), _| *candidate != session_id);
        if let Some(previous) = previous {
            state.journal.remove((session_id, previous));
        }
    }

    fn end_runtime(&self, session_id: Uuid, runtime_id: Option<Uuid>) {
        let mut state = self.state.lock();
        let matches_active = runtime_id
            .is_none_or(|runtime_id| state.active_runtimes.get(&session_id) == Some(&runtime_id));
        if !matches_active {
            return;
        }
        let previous = state.active_runtimes.remove(&session_id);
        state.prompt_owners.remove(&session_id);
        for peer in state.subscribers.values_mut() {
            peer.computer_previews.retain(|(id, _)| *id != session_id);
        }
        state
            .next_sequences
            .retain(|(candidate, _), _| *candidate != session_id);
        if let Some(previous) = previous {
            state.journal.remove((session_id, previous));
        }
    }

    fn emit(
        &self,
        session_id: Uuid,
        runtime_id: Uuid,
        event: WireDriverEvent,
    ) -> anyhow::Result<()> {
        let mut state = self.state.lock();
        if state.active_runtimes.get(&session_id) != Some(&runtime_id) {
            return Ok(());
        }
        if event.kind == "computerUseUpdated" {
            drop(state);
            return self.publish_computer_preview(session_id, runtime_id, event);
        }
        let key = (session_id, runtime_id);
        let sequence = state.next_sequences.entry(key).or_default();
        *sequence = sequence.saturating_add(1);
        let sequence = *sequence;
        let frame = EventFrame::encode(SequencedEvent {
            session_id,
            runtime_id,
            epoch: self.epoch,
            sequence,
            event,
        })?;
        state
            .subscribers
            .retain(|_, peer| peer.enqueue(frame.for_peer(peer.provider_receipts)));
        state.journal.push(key, sequence, frame);
        Ok(())
    }

    #[cfg(test)]
    fn subscribe(
        &self,
        cursors: &[ReplayCursor],
        messages: Outbox,
    ) -> (u64, VecDeque<QueuedFrame>) {
        self.subscribe_with_recovery(cursors, messages, false)
    }

    fn subscribe_with_recovery(
        &self,

        resume_from: &[ReplayCursor],
        messages: Outbox,
        resync: bool,
    ) -> (u64, VecDeque<QueuedFrame>) {
        let cursors: HashMap<_, _> = resume_from
            .iter()
            .filter(|cursor| cursor.epoch == self.epoch)
            .map(|cursor| ((cursor.session_id, cursor.runtime_id), cursor.sequence))
            .collect();
        let mut state = self.state.lock();
        let id = state.next_subscriber_id;
        state.next_subscriber_id = state.next_subscriber_id.saturating_add(1);
        // Register and take a shared snapshot under one lock. Live events
        // accumulate independently while the connection drains the snapshot.
        let provider_receipts = messages.provider_receipts;
        let connection = messages.connection;
        state.subscribers.insert(id, messages);
        let mut replay = VecDeque::new();
        let mut gaps = Vec::new();
        if resync {
            for cursor in resume_from {
                let key = (cursor.session_id, cursor.runtime_id);
                if cursor.epoch != self.epoch
                    || !state.journal.runtimes.contains_key(&key)
                    || state
                        .next_sequences
                        .get(&key)
                        .is_some_and(|n| cursor.sequence > *n)
                {
                    gaps.push(key);
                }
            }
        }
        let invalid = gaps.iter().map(|k| k.0).collect::<HashSet<_>>();
        for (&key, runtime) in &state.journal.runtimes {
            if invalid.contains(&key.0) {
                continue;
            }
            let after = cursors.get(&key).copied().unwrap_or_default();
            if after < runtime.evicted_through {
                gaps.push(key);
                if resync {
                    continue;
                }
            }
            let start = runtime
                .entries
                .partition_point(|entry| entry.sequence <= after);
            replay.extend(runtime.entries.range(start..).map(|entry| QueuedFrame {
                text: entry.frame.for_peer(provider_receipts),
                live_bytes: None,
                terminal_bytes: None,
                chunk: None,
            }));
        }
        if !gaps.is_empty() {
            // v9 understands catalog invalidation. Avoid synthetic driver
            // events, which would incorrectly advance clients' replay cursors.
            state.task_state_revision = state.task_state_revision.saturating_add(1);
            let mut session_ids: Vec<_> = gaps.iter().map(|key| key.0).collect();
            session_ids.sort_unstable();
            session_ids.dedup();
            let invalidate = if resync {
                ServerMessage::ResyncRequired { session_ids }
            } else {
                ServerMessage::TaskStateChanged {
                    revision: state.task_state_revision,
                    session_ids,
                }
            };
            replay.push_back(QueuedFrame {
                text: serde_json::to_string(&invalidate)
                    .expect("catalog invalidation")
                    .into(),
                live_bytes: None,
                terminal_bytes: None,
                chunk: None,
            });
        }
        drop(state);
        // An epoch change can invalidate thousands of cursors at once.
        let count = gaps.len();
        for (session_id, runtime_id) in gaps.into_iter().take(16) {
            let mut event = Diagnostic::scoped("replay.gap", session_id, runtime_id);
            event.connection = connection;
            event.count = Some(count);
            event.warn();
        }
        (id, replay)
    }

    fn disconnect_all(&self) {
        let subscribers = std::mem::take(&mut self.state.lock().subscribers);
        for (_, outgoing) in subscribers {
            outgoing.messages.close();
        }
    }

    /// A stalled subscriber must never block live fan-out or runtime workers.
    /// Closing the queue wakes the connection so it can reconnect and resume.
    fn broadcast(state: &mut HubState, message: ServerMessage, skip: Option<u64>) {
        let text = serde_json::to_string(&message).expect("daemon notification");
        Self::broadcast_text(state, text.into(), skip);
    }

    fn broadcast_text(state: &mut HubState, text: Utf8Bytes, skip: Option<u64>) {
        state
            .subscribers
            .retain(|id, outgoing| Some(*id) == skip || outgoing.enqueue(text.clone()));
    }

    #[cfg(test)]
    fn task_state_changed(&self, source_subscriber_id: u64, session_ids: Vec<Uuid>) {
        let mut state = self.state.lock();
        Self::broadcast_task_state_changed(&mut state, source_subscriber_id, session_ids);
    }

    fn task_session_upserted(&self, source_subscriber_id: u64, session: &AgentSession) {
        let mut state = self.state.lock();
        state
            .catalog_sessions
            .insert(session.id, SessionCatalogEntry::from(session));
        Self::broadcast_task_state_changed(&mut state, source_subscriber_id, vec![session.id]);
    }

    fn task_session_removed(&self, source_subscriber_id: u64, session_id: Uuid) {
        let mut state = self.state.lock();
        state.catalog_sessions.remove(&session_id);
        let ids = if session_id.is_nil() {
            Vec::new()
        } else {
            vec![session_id]
        };
        Self::broadcast_task_state_changed(&mut state, source_subscriber_id, ids);
    }

    fn settings_changed(&self, source_subscriber_id: Option<u64>) {
        let mut state = self.state.lock();
        state.settings_revision = state.settings_revision.saturating_add(1);
        let message = ServerMessage::SettingsChanged {
            revision: state.settings_revision,
        };
        Self::broadcast(&mut state, message, source_subscriber_id);
    }

    fn provider_config_changed(&self, source_subscriber_id: u64, provider: ProviderKind) {
        let mut state = self.state.lock();
        Self::broadcast(
            &mut state,
            ServerMessage::ProviderConfigChanged { provider },
            Some(source_subscriber_id),
        );
    }

    fn composer_drafts_changed(&self, source_subscriber_id: u64) {
        let mut state = self.state.lock();
        state.drafts_revision = state.drafts_revision.saturating_add(1);
        let message = ServerMessage::ComposerDraftsChanged {
            revision: state.drafts_revision,
        };
        Self::broadcast(&mut state, message, Some(source_subscriber_id));
    }

    fn quota_updated(&self, provider: ProviderKind) {
        let mut state = self.state.lock();
        Self::broadcast(&mut state, ServerMessage::QuotaUpdated { provider }, None);
    }

    fn replace_task_catalog(&self, projects: &[Project], sessions: &[AgentSession]) {
        let mut state = self.state.lock();
        state.catalog_projects = projects
            .iter()
            .map(|project| (project.id, ProjectCatalogEntry::from(project)))
            .collect();
        state.catalog_sessions = sessions
            .iter()
            .map(|session| (session.id, SessionCatalogEntry::from(session)))
            .collect();
    }

    fn task_state_saved(
        &self,
        source_subscriber_id: u64,
        projects: &[Project],
        sessions: &[AgentSession],
    ) {
        let mut state = self.state.lock();
        let mut changed = false;
        let mut changed_session_ids = Vec::new();
        for project in projects {
            let next = ProjectCatalogEntry::from(project);
            changed |= state
                .catalog_projects
                .insert(project.id, next.clone())
                .is_none_or(|previous| previous != next);
        }
        for session in sessions {
            let next = SessionCatalogEntry::from(session);
            let session_changed = state
                .catalog_sessions
                .insert(session.id, next.clone())
                .is_none_or(|previous| previous != next);
            if session_changed {
                changed = true;
                changed_session_ids.push(session.id);
            }
        }
        if changed {
            Self::broadcast_task_state_changed(
                &mut state,
                source_subscriber_id,
                changed_session_ids,
            );
        }
    }

    fn broadcast_task_state_changed(
        state: &mut HubState,
        source_subscriber_id: u64,
        session_ids: Vec<Uuid>,
    ) {
        state.task_state_revision = state.task_state_revision.saturating_add(1);
        let message = ServerMessage::TaskStateChanged {
            revision: state.task_state_revision,
            session_ids,
        };
        Self::broadcast(state, message, Some(source_subscriber_id));
    }

    fn cached_response(&self, key: ResponseKey) -> Option<ResponseOutcome> {
        self.state
            .lock()
            .responses
            .iter()
            .rev()
            .find_map(|(cached_id, outcome, _)| (*cached_id == key).then(|| outcome.clone()))
    }

    fn cache_response(&self, key: ResponseKey, outcome: &ResponseOutcome) {
        // Bulk read-only snapshots (file bytes, usage history, quota history)
        // are cheap/idempotent to re-fetch; caching copies would double-serialize
        // large payloads and evict mutation replay entries.
        if matches!(
            outcome,
            ResponseOutcome::Ok {
                payload: ResponsePayload::BlobData { .. }
                    | ResponsePayload::TaskState { .. }
                    | ResponsePayload::Session { .. }
                    | ResponsePayload::UsageHistory { .. }
                    | ResponsePayload::QuotaHistory { .. }
            }
        ) {
            return;
        }
        // Outcomes carry serde payloads whose in-memory size tracks their
        // serialized form closely enough for a cache budget.
        let bytes = serde_json::to_string(outcome)
            .map(|serialized| serialized.len())
            .unwrap_or(0);
        if bytes > MAX_CACHED_RESPONSE_BYTES {
            return;
        }
        let outcome = outcome.clone();
        let mut state = self.state.lock();
        state.cached_response_bytes = state.cached_response_bytes.saturating_add(bytes);
        state.responses.push_back((key, outcome, bytes));
        while state.responses.len() > MAX_CACHED_RESPONSES
            || state.cached_response_bytes > MAX_CACHED_RESPONSE_BYTES
        {
            if let Some((_, _, evicted_bytes)) = state.responses.pop_front() {
                state.cached_response_bytes =
                    state.cached_response_bytes.saturating_sub(evicted_bytes);
            }
        }
    }
}

pub fn serve(
    listener: TcpListener,
    token: String,
    backend: Arc<dyn Backend>,
    shutdown: Arc<AtomicBool>,
    options: ServerOptions,
) -> anyhow::Result<()> {
    let listener =
        smol::Async::new(listener).context("could not configure launcher-daemon listener")?;
    let hub = Arc::new(Hub {
        store_id: backend.store_id(),
        previews: preview::Service::configured(
            listener.get_ref().local_addr()?.port(),
            shutdown.clone(),
        )?,
        computer_host: backend.computer_host().filter(|_| cfg!(debug_assertions)),
        shutdown: shutdown.clone(),
        ..Hub::default()
    });
    let dispatcher = Arc::new(RequestDispatcher::new(backend.clone(), hub.clone())?);
    let managed = options
        .identity
        .as_ref()
        .is_some_and(|id| id.installation_kind == launcher_protocol::InstallationKind::Managed);
    if !managed || !options.enable_background_quota {
        dispatcher.activate(shutdown.clone(), options.enable_background_quota);
    }
    launcher_diagnostics::Event::new("daemon.serving").emit();
    let options = Arc::new(options);
    let mut active_connections = ActiveConnections::default();
    let mut last_sweep = None::<std::time::Instant>;
    while !shutdown.load(Ordering::Acquire) {
        if last_sweep.is_none_or(|prior| prior.elapsed() >= Duration::from_secs(30 * 60))
            && dispatcher.schedule_asset_sweep()
        {
            last_sweep = Some(std::time::Instant::now());
        }
        match listener.get_ref().accept() {
            Ok((stream, _)) => {
                let Some(tcp) = active_connections.register(&stream)? else {
                    let mut event = Diagnostic::new("connection.limit_reached");
                    event.cap = Some(MAX_CONNECTIONS);
                    event.warn();
                    continue;
                };
                let token = token.clone();
                let dispatcher = dispatcher.clone();
                let hub = hub.clone();
                let shutdown = shutdown.clone();
                let options = options.clone();
                std::thread::Builder::new()
                    .name("launcher-daemon-connection".into())
                    .spawn(move || {
                        let started = std::time::Instant::now();
                        let mut failure = Diagnostic::new("connection.failed");
                        failure.operation = Some("handshake");
                        if let Err(error) = handle_connection(
                            (stream, tcp),
                            &token,
                            dispatcher,
                            hub,
                            shutdown.clone(),
                            &options,
                            &mut failure,
                        ) && !shutdown.load(Ordering::Acquire)
                        {
                            failure.elapsed_ms = Some(started.elapsed().as_millis() as u64);
                            failure.classify_error_only(error.root_cause());
                            failure.error();
                        }
                    })
                    .context("could not start launcher-daemon connection thread")?;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                smol::block_on(smol::future::or(listener.readable(), async {
                    smol::Timer::after(SHUTDOWN_CHECK_INTERVAL).await;
                    Ok(())
                }))?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error).context("launcher-daemon listener failed"),
        }
    }
    hub.disconnect_all();
    drop(active_connections);
    if !dispatcher.finish_saves(SHUTDOWN_SAVE_GRACE) {
        Diagnostic::new("daemon.save_drain_timeout").error();
    }
    backend.shutdown();
    Ok(())
}

fn handle_connection(
    (stream, tcp): (TcpStream, Arc<TcpStream>),
    expected_token: &str,
    dispatcher: Arc<RequestDispatcher>,
    hub: Arc<Hub>,
    shutdown: Arc<AtomicBool>,
    options: &ServerOptions,
    failure: &mut Diagnostic,
) -> anyhow::Result<()> {
    // Accepted sockets can inherit the listener's nonblocking flag on some
    // platforms. Only the time-limited handshake uses blocking I/O.
    stream.set_nonblocking(false)?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_HANDSHAKE_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_HANDSHAKE_MESSAGE_BYTES));
    let (mut socket, web_login) = if let Some(web) = &options.web_ui {
        let Some(upgraded) = web.accept(stream, config, &options.allowed_origins)? else {
            return Ok(());
        };
        upgraded
    } else {
        let allowed_origins = options.allowed_origins.clone();
        let socket = accept_hdr_with_config(
            stream,
            move |request: &HandshakeRequest, response: HandshakeResponse| {
                validate_handshake(request, response, &allowed_origins)
            },
            Some(config),
        )
        .context("WebSocket handshake failed")?;
        (socket, None)
    };
    // Credential checks precede dispatch. A manager controls only its
    // private worker, a desktop only its own child. The public business
    // token of an exposed child never grants supervision rights.
    let mut gateway_ticket = None;
    let hello = loop {
        match socket.read()? {
            Message::Text(text) => match serde_json::from_str::<ClientMessage>(&text) {
                Ok(message) => {
                    if text.contains("gatewayTicket")
                        && options.identity.as_ref().is_some_and(|id| {
                            id.installation_kind == launcher_protocol::InstallationKind::Managed
                        })
                    {
                        gateway_ticket =
                            serde_json::from_str::<serde_json::Value>(&text)?["gatewayTicket"]
                                .as_str()
                                .map(str::to_owned);
                    }
                    break message;
                }
                Err(error) => {
                    #[derive(serde::Deserialize)]
                    #[serde(deny_unknown_fields)]
                    struct Control {
                        maintenance: String,
                        token: String,
                        #[serde(default)]
                        confirmed: Vec<String>,
                    }
                    let Ok(control) = serde_json::from_str::<Control>(&text) else {
                        return Err(error.into());
                    };
                    let managed = options.identity.as_ref().is_some_and(|id| {
                        id.installation_kind == launcher_protocol::InstallationKind::Managed
                    });
                    let owner = !managed
                        && options
                            .desktop_control
                            .is_some_and(|key| token_matches(&key.to_string(), &control.token));
                    if web_login.is_some()
                        || (!control.confirmed.is_empty()
                            && (!owner || control.maintenance != "drain"))
                        || !(owner || (managed && token_matches(expected_token, &control.token)))
                    {
                        bail!("maintenance rejected");
                    }
                    let blockers = match control.maintenance.as_str() {
                        "activate" if managed => {
                            dispatcher.activate(shutdown.clone(), options.enable_background_quota);
                            Vec::new()
                        }
                        "shutdown" if owner => {
                            socket.send(Message::text("[]"))?;
                            shutdown.store(true, Ordering::Release);
                            return Ok(());
                        }
                        "drain" if owner => {
                            dispatcher.maintenance_with_confirmation("drain", &control.confirmed)?
                        }
                        action => dispatcher.maintenance(action)?,
                    };
                    socket.send(Message::text(serde_json::to_string(&blockers)?))?;
                    let _ = socket.close(None);
                    return Ok(());
                }
            },
            Message::Ping(_) => socket.flush()?,
            Message::Close(_) => return Ok(()),
            _ => {}
        }
    };
    let ClientMessage::Hello {
        protocol_version,
        client_id,
        token,
        mut resume_from,
        resume_pages,
        probe_only,
        expected_instance_id,
        expected_store_id,
        supports_resync,
        supports_chunks,
        supports_provider_receipts,
        supports_daemon_runtime,
        transfer_only,
        ..
    } = hello
    else {
        bail!("first daemon message was not a hello");
    };
    if protocol_version != PROTOCOL_VERSION {
        Diagnostic::new("connection.protocol_mismatch").warn();
        write_json(
            &mut socket,
            &ServerMessage::Rejected {
                message: format!(
                    "protocol {protocol_version} is unsupported; expected {PROTOCOL_VERSION}"
                ),
            },
        )?;
        return Ok(());
    }
    let login = match web_login {
        Some(mode) => options
            .web_ui
            .as_ref()
            .context("Web UI is disabled")?
            .login(mode, expected_token, &token),
        None if token_matches(expected_token, &token) => Ok(None),
        None => Err(()),
    };
    let Ok(remembered_session) = login else {
        Diagnostic::new("connection.authentication_failed").warn();
        write_json(
            &mut socket,
            &ServerMessage::Rejected {
                message: "authentication failed".into(),
            },
        )?;
        return Ok(());
    };
    failure.connection = (!client_id.is_nil()).then_some(client_id);
    failure.operation = Some("resume");
    let identity = options.identity.as_ref();
    let instance_id = identity.and_then(|info| info.instance_id);
    if expected_instance_id.is_some() && expected_instance_id != instance_id {
        Diagnostic::new("connection.instance_mismatch").warn();
        write_json(
            &mut socket,
            &ServerMessage::Rejected {
                message: "instance mismatch".into(),
            },
        )?;
        return Ok(());
    }
    if expected_store_id.is_some() && expected_store_id != hub.store_id {
        Diagnostic::new("connection.store_mismatch").warn();
        write_json(
            &mut socket,
            &ServerMessage::Rejected {
                message: "store mismatch".into(),
            },
        )?;
        return Ok(());
    }
    let transfer = if transfer_only == Some(true) {
        let permit = if resume_pages.is_some() || probe_only == Some(true) {
            Err("invalid transfer handshake")
        } else {
            dispatcher.transfer()
        };
        match permit {
            Ok(permit) => Some(permit),
            Err(message) => {
                let mut event = Diagnostic::new("connection.transfer_rejected");
                event.connection = Some(client_id);
                event.classify_only(message);
                event.warn();
                write_json(
                    &mut socket,
                    &ServerMessage::Rejected {
                        message: message.into(),
                    },
                )?;
                return Ok(());
            }
        }
    } else {
        None
    };
    let version = identity.map(|info| info.release_version.clone());
    write_json(
        &mut socket,
        &ServerMessage::Hello {
            instance_id,
            store_id: hub.store_id,
            protocol_version: PROTOCOL_VERSION,
            daemon_version: version.clone().unwrap_or_else(|| "unknown".into()),
            release_version: version,
            build_id: identity.and_then(|info| info.build_id.clone()),
            epoch: Some(hub.epoch),
            installation_kind: identity.map(|info| info.installation_kind),
            capabilities: Some({
                let mut capabilities = vec![
                    "daemonInfo".into(),
                    "providerReceipts".into(),
                    "daemonRuntime".into(),
                    "compactTaskAck".into(),
                    "conditionalDrafts".into(),
                    "workspaceReceipts".into(),
                    "hostWorkspace".into(),
                    "hostFilePicker".into(),
                    "conditionalSettings".into(),
                    "guardedDiscard".into(),
                    "guardedCommit".into(),
                    "versionedFiles".into(),
                    "editorDrafts".into(),
                    "pagedResume".into(),
                    "sessionHeads".into(),
                    "subagentHistory".into(),
                    "resyncRequired".into(),
                    "responseChunks".into(),
                    "operationReview".into(),
                    "dedicatedTransfers".into(),
                    "pathTransfers".into(),
                    #[cfg(unix)]
                    "terminalV2".into(),
                ];
                if hub.previews.is_some() {
                    capabilities.push("servicePreview".into());
                }
                if hub.computer_host.is_some() {
                    capabilities.push("computerUseDev".into());
                }
                if options.desktop_control.is_some() {
                    capabilities.push("desktopDrain".into());
                }
                capabilities
            }),
            remembered_session: remembered_session.or(gateway_ticket),
        },
    )?;
    if probe_only == Some(true) {
        // Authenticate exactly as for an interactive connection, but never allocate
        // its subscriber queue, replay transcripts or dispatch commands.
        let _ = socket.close(None);
        return Ok(());
    }
    if let Some(pages) = resume_pages {
        // No journal snapshot is taken until the last cursor is in. Live
        // delivery and replay are then captured under the same hub lock.
        if !resume_from.is_empty() || !(1..=launcher_protocol::MAX_RESUME_PAGES).contains(&pages) {
            bail!("invalid replay cursor page count");
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        for _ in 0..pages {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                bail!("timed out receiving replay cursors");
            }
            socket.get_mut().set_read_timeout(Some(remaining))?;
            let ClientMessage::ResumePage { cursors } = read_client_message(&mut socket)? else {
                bail!("missing replay cursor page");
            };
            if cursors.is_empty() || cursors.len() > launcher_protocol::RESUME_PAGE_SIZE {
                bail!("invalid replay cursor page");
            }
            resume_from.extend(cursors);
        }
    }
    socket.set_config(|config| {
        config.max_message_size = Some(MAX_WIRE_MESSAGE_BYTES);
        config.max_frame_size = Some(MAX_WIRE_MESSAGE_BYTES);
    });
    let (mut outgoing, outgoing_rx) = Outbox::bounded(MAX_QUEUED_MESSAGES_PER_SUBSCRIBER);
    outgoing.connection = failure.connection;
    outgoing.resumable = supports_resync == Some(true);
    outgoing.chunks = supports_chunks == Some(true);
    outgoing.provider_receipts = supports_provider_receipts == Some(true);
    outgoing.daemon_runtime = supports_daemon_runtime == Some(true);
    let remote_peer = tcp
        .peer_addr()
        .is_ok_and(|address| !address.ip().is_loopback());
    let mut connection = Connection::new(socket, tcp, outgoing_rx)?;
    if instance_id.is_some() || remote_peer {
        connection = connection.with_heartbeat(Duration::from_secs(30));
    }
    let subscription = if transfer.is_some() {
        None
    } else {
        let (id, replay) = dispatcher.subscribe(
            &resume_from,
            outgoing.clone(),
            supports_resync == Some(true),
        )?;
        connection = connection.with_backlog(replay);
        Some(Subscription { id, hub: &hub })
    };
    // Attachment commands never own runtimes or publish catalog changes.
    failure.operation = Some("active");
    let source_id = subscription.as_ref().map_or(u64::MAX, |s| s.id);
    if transfer.is_none() {
        let mut event = outgoing.diagnostic("connection.accepted");
        event.count = Some(resume_from.len());
        event.emit();
    }
    while !shutdown.load(Ordering::Acquire) {
        if outgoing.messages.is_closed() {
            outgoing.diagnostic("connection.subscriber_dropped").warn();
            break;
        }
        let Some(event) = connection
            .recv()
            .context("launcher-daemon WebSocket failed")?
        else {
            break;
        };
        match event {
            Event::Outgoing(mut message) => {
                if message.chunk.is_some() {
                    connection.send_queued(message.next_chunk()?)?;
                    if message.chunk.is_some() {
                        connection.continue_after_read(message);
                    }
                } else {
                    connection.send_queued(message.text.clone())?;
                }
            }
            Event::Incoming(text) => match serde_json::from_str(text.as_ref()) {
                incoming
                    if transfer.is_some()
                        && !matches!(&incoming,
                            Ok(ClientMessage::Request(r)) if !r.request_id.is_nil() && transfer_command(&r.command)
                        ) =>
                {
                    connection.send_text(serde_json::to_string(&ServerMessage::Rejected {
                        message: "expected attachment request".into(),
                    })?)?;
                    connection.close();
                    break;
                }
                Ok(ClientMessage::Request(request)) => {
                    if let Err(message) =
                        dispatcher.dispatch(request, outgoing.clone(), source_id, text.len())
                    {
                        connection.send_text(serde_json::to_string(&ServerMessage::Rejected {
                            message: message.into(),
                        })?)?;
                        connection.close();
                        break;
                    }
                }
                Ok(ClientMessage::Shutdown) => {
                    if options.allow_shutdown
                        && options.desktop_control.is_none()
                        && web_login.is_none()
                    {
                        shutdown.store(true, Ordering::Release);
                        connection
                            .send_text(serde_json::to_string(&ServerMessage::ShuttingDown)?)?;
                        break;
                    }
                    connection.send_text(serde_json::to_string(&ServerMessage::Rejected {
                        message: "daemon shutdown is managed by its service owner".into(),
                    })?)?;
                }
                Ok(ClientMessage::Hello { .. } | ClientMessage::ResumePage { .. }) => {}
                Err(error) => {
                    let request_id = unsupported_request_id(&text);
                    let mut event = outgoing.diagnostic("connection.invalid_message");
                    event.classify_error_only(&error);
                    event.request = request_id;
                    event.output_bytes = Some(text.len() as u64);
                    event.warn();
                    if let Some(request_id) = request_id {
                        enqueue_response(
                            &outgoing,
                            request_id,
                            ResponseOutcome::Error {
                                error: RpcError {
                                    message:
                                        "Unsupported request. Check the client and daemon versions."
                                            .into(),
                                },
                            },
                        );
                    }
                }
            },
        }
    }
    Ok(())
}

// Older clients may still send retired commands before each prompt. Fail
// those requests promptly without dispatching them or decoding their payload.
fn unsupported_request_id(text: &str) -> Option<Uuid> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Envelope<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
        request_id: Uuid,
    }
    let envelope: Envelope<'_> = serde_json::from_str(text).ok()?;
    (envelope.kind == "request" && !envelope.request_id.is_nil()).then_some(envelope.request_id)
}

pub(crate) fn validate_handshake(
    request: &HandshakeRequest,
    response: HandshakeResponse,
    allowed_origins: &HashSet<String>,
) -> Result<HandshakeResponse, ErrorResponse> {
    if request.uri().path() != "/v1" {
        return Err(handshake_error(
            StatusCode::NOT_FOUND,
            "unknown daemon endpoint",
        ));
    }
    let is_native_client = request
        .headers()
        .get(NATIVE_CLIENT_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == NATIVE_CLIENT_HEADER_VALUE);
    if let Some(origin) = request.headers().get(ORIGIN) {
        let allowed = origin
            .to_str()
            .ok()
            .is_some_and(|origin| allowed_origins.contains(origin));
        if !allowed && !is_native_client {
            return Err(handshake_error(
                StatusCode::FORBIDDEN,
                "WebSocket origin is not allowed",
            ));
        }
    }
    Ok(response)
}

fn handshake_error(status: StatusCode, message: &str) -> ErrorResponse {
    tungstenite::http::Response::builder()
        .status(status)
        .body(Some(message.to_owned()))
        .expect("static WebSocket rejection is valid")
}

fn token_matches(expected: &str, candidate: &str) -> bool {
    expected.as_bytes().ct_eq(candidate.as_bytes()).into()
}

fn transfer_command(command: &Command) -> bool {
    matches!(
        command,
        Command::StoreBlob { .. }
            | Command::Transfer { .. }
            | Command::ImportAttachment { .. }
            | Command::ReadBlob { .. }
            | Command::ReadAttachment { .. }
    )
}

// A transfer socket never receives a cached response to an unrelated
// command, even on overload. A normal socket can still retry a transfer.
type ResponseKey = (Uuid, Option<std::mem::Discriminant<Command>>);
fn response_key(request: &Request) -> ResponseKey {
    (
        request.request_id,
        (transfer_command(&request.command)
            || matches!(&request.command, Command::Workspace { operation } if operation.is_mutation()))
            .then(|| std::mem::discriminant(&request.command)),
    )
}

fn command_targets_runtime(command: &Command) -> bool {
    matches!(
        command,
        Command::AttachSession
            | Command::Start { .. }
            | Command::StartTask { .. }
            | Command::ReadRuntimeOptions
            | Command::CommitSession { .. }
            | Command::ResolveOperation { .. }
            | Command::Prompt { .. }
            | Command::Steer { .. }
            | Command::Goal { .. }
            | Command::RenameSession { .. }
            | Command::Cancel
            | Command::CancelTurn { .. }
            | Command::CancelComputerUse
            | Command::WatchComputerUse { .. }
            | Command::StopComputerUse { .. }
            | Command::RefreshBackgroundWork
            | Command::StopBackgroundWork { .. }
            | Command::Respond { .. }
            | Command::RespondUserInput { .. }
            | Command::RunComputerTool { .. }
            | Command::RejectComputerTool { .. }
            | Command::ApplyOptions { .. }
            | Command::Fork { .. }
            | Command::ForkSessionFromResponse { .. }
            | Command::CloseSession
            | Command::RemoveSession
    ) || terminal_command(command)
}

// A cached ACK cannot restore a connection-bound subscription or authorize
// the current writer. Terminal operations always consult the live registry.
fn terminal_command(command: &Command) -> bool {
    matches!(
        command,
        Command::OpenTerminal { .. }
            | Command::CreateTerminal { .. }
            | Command::ListTerminals { .. }
            | Command::AttachTerminal { .. }
            | Command::DetachTerminal
            | Command::SetTerminalKeepAlive { .. }
            | Command::WriteTerminal { .. }
            | Command::ResizeTerminal { .. }
            | Command::CloseTerminal
    )
}

enum HandledRequest {
    Cached,
    Failed,
    Succeeded,
}

enum TaskCatalogAction {
    None,
    Load,
    Save {
        projects: Vec<Project>,
        compact_ack: bool,
    },
    Changed,
}

// These operations compare request digests in durable storage. A memory
// cache keyed by id alone must never bypass that comparison.
fn durable_operation(command: &Command) -> bool {
    matches!(
        command,
        Command::CommitSession { .. }
            | Command::ResolveOperation { .. }
            | Command::Prompt { .. }
            | Command::Cancel
            | Command::CancelTurn { .. }
            | Command::Respond { .. }
            | Command::RespondUserInput { .. }
            | Command::Fork { .. }
            | Command::ForkSessionFromResponse { .. }
    )
}

fn process_request(
    request: Request,
    outgoing: Outbox,
    source_subscriber_id: u64,
    backend: Arc<dyn Backend>,
    hub: Arc<Hub>,
    wait: Duration,
) -> (HandledRequest, ResponseOutcome) {
    let request_id = request.request_id;
    let key = response_key(&request);
    let notification = request_id.is_nil();
    let session_id = request.session_id;
    let runtime_id = request.runtime_id;
    let cacheable = !matches!(request.command, Command::Transfer { .. })
        && !crate::daemon::discovery::is_discovery(&request.command)
        && !durable_operation(&request.command)
        && !terminal_command(&request.command)
        && !matches!(
            request.command,
            Command::AuthorizeComputerUse { .. }
                | Command::SetComputerUse { .. }
                | Command::RevokeComputerApp { .. }
                | Command::InviteComputerUse
                | Command::WatchComputerUse { .. }
                | Command::StopComputerUse { .. }
                | Command::CancelComputerUse
        )
        && !matches!(
            request.command,
            Command::AttachSession
                | Command::StartTask { .. }
                | Command::ReadRuntimeOptions
                | Command::SessionHead
                | Command::ReviewOperations
        );
    let publishes_session = matches!(
        request.command,
        Command::CommitSession { .. } | Command::Prompt { .. } | Command::ApplyOptions { .. }
    );
    let task_catalog_action = task_catalog_action(&request.command);
    // The hub owns the generation across idle mailbox retirement. Close only
    // the addressed generation unless the operation invalidates the session.
    let closes_runtime = match request.command {
        Command::CloseSession => Some(Some(runtime_id)),
        Command::RemoveSession => Some(None),
        _ => None,
    };
    let updates_settings = matches!(
        &request.command,
        Command::SetComputerUse { .. }
            | Command::RevokeComputerApp { .. }
            | Command::UpdateSettings { .. }
            | Command::PatchSettings { .. }
    );
    let provider_config_mutation = match &request.command {
        Command::UpsertProviderSkill { provider, .. }
        | Command::DeleteProviderSkill { provider, .. }
        | Command::UpsertProviderMcp { provider, .. }
        | Command::DeleteProviderMcp { provider, .. }
        | Command::SetProviderMcpEnabled { provider, .. }
        | Command::UpdateProviderClient { provider, .. }
        | Command::RefreshProviderModels { provider, .. } => Some(*provider),
        _ => None,
    };
    let updates_composer_drafts = matches!(
        &request.command,
        Command::SaveComposerDrafts { .. }
            | Command::ApplyComposerDraftChanges { .. }
            | Command::CompareComposerDraftChanges { .. }
            | Command::RemoveSession
    );
    let starts_runtime = matches!(
        &request.command,
        Command::Start { .. } | Command::StartTask { .. }
    );
    let diagnostic = outgoing.request_diagnostic(&request);
    let (mut outcome, executed) = if !notification
        && cacheable
        && let Some(cached) = hub.cached_response(key)
    {
        let mut event = diagnostic("rpc.cached");
        event.wait_ms = Some(wait.as_millis() as u64);
        event.emit();
        (cached, false)
    } else {
        let provider = match &request.command {
            Command::ProbeProvider { provider, .. }
            | Command::UpdateProviderClient { provider, .. }
            | Command::CancelProviderUpdate { provider, .. }
            | Command::RefreshProviderModels { provider, .. }
            | Command::InspectProvider { provider, .. }
            | Command::ReadProviderSkill { provider, .. }
            | Command::UpsertProviderSkill { provider, .. }
            | Command::DeleteProviderSkill { provider, .. }
            | Command::ReadProviderMcp { provider, .. }
            | Command::UpsertProviderMcp { provider, .. }
            | Command::DeleteProviderMcp { provider, .. }
            | Command::SetProviderMcpEnabled { provider, .. }
            | Command::FetchPlanUsage { provider, .. }
            | Command::LoadQuotaHistory { provider }
            | Command::ListProviderSessions { provider, .. } => Some(provider.id()),
            _ => None,
        };
        let user_action = request.command.trace_rpc_success();
        let started = std::time::Instant::now();
        let mut sink = hub.event_sink(session_id, runtime_id);
        sink.subscriber_id = Some(source_subscriber_id);
        sink.is_prompt_request = matches!(request.command, Command::Prompt { .. });
        sink.observed = Arc::downgrade(&outgoing.observed);
        let notify_write = notification && matches!(request.command, Command::WriteTerminal { .. });
        let start =
            (starts_runtime && !backend.manages_runtime_start()).then(|| sink.begin_runtime());
        let result = backend.handle(request, sink);
        if let Some(start) = start
            && result.is_ok()
        {
            start.commit();
        }
        if notify_write && let Err(error) = &result {
            // Older clients send input without a reply channel. Report a
            // rejected or partial write only to its sender. Terminal controls
            // never participate in chat replay or advance the output cursor.
            let peer = TerminalPeer {
                id: source_subscriber_id,
                epoch: hub.epoch,
                outgoing: outgoing.clone(),
            };
            peer.enqueue(peer.encode(
                session_id,
                runtime_id,
                0,
                WireDriverEvent::new("terminalError", error.to_string().into()),
            ));
        }
        let elapsed = started.elapsed();
        launcher_diagnostics::request_handled();
        let failure = result
            .as_ref()
            .ok()
            .and_then(ResponsePayload::diagnostic_failure);
        let failed = result.is_err() || failure.is_some();
        let slow = wait + elapsed >= Duration::from_millis(250);
        if failed || user_action || slow {
            let name = if failed {
                "rpc.failed"
            } else if starts_runtime {
                "rpc.runtime_started"
            } else if user_action {
                "rpc.completed"
            } else {
                "rpc.slow"
            };
            let mut event = diagnostic(name);
            event.provider = provider;
            event.cause = failure;
            event.wait_ms = Some(wait.as_millis() as u64);
            event.elapsed_ms = Some(elapsed.as_millis() as u64);
            if let Err(error) = &result {
                event.describe_error(error.root_cause());
                event.sqlite_code = error
                    .downcast_ref::<rusqlite::Error>()
                    .and_then(rusqlite::Error::sqlite_error)
                    .map(|err| err.extended_code.get());
                event.os_error = error
                    .downcast_ref::<std::io::Error>()
                    .and_then(std::io::Error::raw_os_error);
            }
            if failed {
                event.error();
            } else if wait >= Duration::from_millis(250) || elapsed >= Duration::from_secs(2) {
                event.warn();
            } else {
                event.emit();
            }
        }
        let outcome = match result {
            Ok(payload) => ResponseOutcome::Ok { payload },
            Err(error) => ResponseOutcome::Error {
                error: RpcError::from(error),
            },
        };
        (outcome, true)
    };
    if executed {
        if let Some(generation) = closes_runtime
            && matches!(outcome, ResponseOutcome::Ok { .. })
        {
            hub.end_runtime(session_id, generation);
        }
        match (&task_catalog_action, &outcome) {
            (
                TaskCatalogAction::Load,
                ResponseOutcome::Ok {
                    payload:
                        ResponsePayload::TaskState {
                            projects, sessions, ..
                        },
                },
            ) => hub.replace_task_catalog(projects, sessions),
            (
                TaskCatalogAction::Save {
                    projects,
                    compact_ack,
                },
                ResponseOutcome::Ok {
                    payload: ResponsePayload::TaskStateSaved { sessions },
                },
            ) => {
                hub.task_state_saved(source_subscriber_id, projects, sessions);
                if *compact_ack {
                    outcome = ResponseOutcome::Ok {
                        payload: ResponsePayload::Ack,
                    };
                }
            }
            (
                TaskCatalogAction::Changed,
                ResponseOutcome::Ok {
                    payload: ResponsePayload::SessionForked { session },
                },
            ) => hub.task_session_upserted(source_subscriber_id, session),
            (TaskCatalogAction::Changed, ResponseOutcome::Ok { .. }) => {
                hub.task_session_removed(source_subscriber_id, session_id);
            }
            _ => {}
        }
        if publishes_session && matches!(outcome, ResponseOutcome::Ok { .. }) {
            Hub::broadcast_task_state_changed(
                &mut hub.state.lock(),
                source_subscriber_id,
                vec![session_id],
            );
        }
        if updates_settings && matches!(&outcome, ResponseOutcome::Ok { .. }) {
            hub.settings_changed(Some(source_subscriber_id));
        }
        if let Some(provider) = provider_config_mutation
            && matches!(&outcome, ResponseOutcome::Ok { .. })
        {
            hub.provider_config_changed(source_subscriber_id, provider);
        }
        if updates_composer_drafts && matches!(&outcome, ResponseOutcome::Ok { .. }) {
            hub.composer_drafts_changed(source_subscriber_id);
        }
    }
    let handled = match &outcome {
        _ if !executed => HandledRequest::Cached,
        ResponseOutcome::Error { .. } => HandledRequest::Failed,
        ResponseOutcome::Ok { .. } => HandledRequest::Succeeded,
    };
    if !notification && executed && cacheable {
        hub.cache_response(key, &outcome);
    }
    (handled, outcome)
}

#[cfg(test)]
fn handle_request(
    request: Request,
    outgoing: Outbox,
    source_subscriber_id: u64,
    backend: Arc<dyn Backend>,
    hub: Arc<Hub>,
) -> HandledRequest {
    let id = request.request_id;
    let (handled, outcome) = process_request(
        request,
        outgoing.clone(),
        source_subscriber_id,
        backend,
        hub,
        Duration::ZERO,
    );
    if !id.is_nil() {
        enqueue_response(&outgoing, id, outcome);
    }
    handled
}

// One original allocation stays charged to the connection for the entire
// response. Encode only one slice at a time, checking for control traffic
// between slices even when the client's link is slow.
const RESPONSE_CHUNK_BYTES: usize = 80 * 1024;
impl QueuedFrame {
    fn next_chunk(&mut self) -> serde_json::Result<String> {
        let (request_id, index, offset) = self.chunk.take().expect("chunk cursor");
        let end = self
            .text
            .floor_char_boundary((offset + RESPONSE_CHUNK_BYTES).min(self.text.len()));
        let last = end == self.text.len();
        let data = self.text[offset..end].to_owned();
        if !last {
            self.chunk = Some((request_id, index + 1, end));
        }
        serde_json::to_string(&ServerMessage::ResponseChunk {
            request_id,
            index,
            last,
            data,
        })
    }
}

fn enqueue_response(outgoing: &Outbox, request_id: Uuid, outcome: ResponseOutcome) {
    let message = ServerMessage::Response {
        request_id,
        outcome,
    };
    match serde_json::to_string(&message) {
        Ok(text)
            if text.len() > MAX_QUEUED_BYTES_PER_SUBSCRIBER
                || (!outgoing.chunks && text.len() > MAX_WIRE_MESSAGE_BYTES) =>
        {
            let mut event = outgoing.diagnostic("rpc.response_too_large");
            event.request = Some(request_id);
            event.output_bytes = Some(text.len() as u64);
            event.error();
            enqueue_response(outgoing, request_id, ResponseOutcome::Error { error:RpcError {
                message:"response exceeds negotiated limit; recover with a compatible client or smaller selection".into()
            }});
        }
        Ok(text) => {
            let split = outgoing.chunks && text.len() > RESPONSE_CHUNK_BYTES;
            outgoing.enqueue_frame(text.into(), split.then_some(request_id));
        }
        Err(_) => {
            let mut event = outgoing.diagnostic("rpc.response_encode_failed");
            event.request = Some(request_id);
            event.error();
            outgoing.messages.close();
        }
    }
}

fn task_catalog_action(command: &Command) -> TaskCatalogAction {
    match command {
        Command::LoadTaskState => TaskCatalogAction::Load,
        Command::SaveTaskState {
            projects,
            compact_ack,
            ..
        } => TaskCatalogAction::Save {
            projects: projects.clone(),
            compact_ack: *compact_ack == Some(true),
        },
        Command::Workspace {
            operation: crate::WorkspaceOperation::EnsureProject { .. },
        }
        | Command::RemoveSession
        | Command::ForkSessionFromResponse { .. } => TaskCatalogAction::Changed,
        _ => TaskCatalogAction::None,
    }
}

fn read_client_message(socket: &mut WebSocket<TcpStream>) -> anyhow::Result<ClientMessage> {
    loop {
        match socket.read()? {
            Message::Text(text) => return Ok(serde_json::from_str(text.as_ref())?),
            Message::Ping(_) => socket.flush()?,
            Message::Close(_) => bail!("client closed during daemon handshake"),
            _ => {}
        }
    }
}

fn write_json<S: io::Read + io::Write, T: serde::Serialize>(
    socket: &mut WebSocket<S>,
    value: &T,
) -> anyhow::Result<()> {
    socket.send(Message::Text(serde_json::to_string(value)?.into()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::daemon::LauncherBackend;
    #[cfg(unix)]
    use crate::model::Project;
    use crate::model::{AgentSession, ProviderKind};
    #[cfg(unix)]
    use crate::persistence::StateStore;
    #[cfg(unix)]
    use crate::settings::DaemonSettingsStore;
    use crate::{DaemonSettings, WireDriverStartOptions};
    #[cfg(unix)]
    use base64::Engine as _;
    use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded, unbounded};
    use launcher_client::{DaemonClient, DaemonSupervisor};
    use serde_json::json;
    use std::path::PathBuf;

    #[test]
    fn utf8_chunks_keep_one_byte_reservation_and_preserve_order() {
        let (mut outgoing, rx) = Outbox::bounded(1);
        outgoing.chunks = true;
        let id = Uuid::new_v4();
        let text = format!("{}你好🚀", "a".repeat(RESPONSE_CHUNK_BYTES - 1));
        assert!(outgoing.enqueue_frame(text.clone().into(), Some(id)));
        let mut frame = rx.try_recv().unwrap();
        let mut assembled = String::new();
        for expected in 0..2 {
            let ServerMessage::ResponseChunk {
                request_id,
                index,
                last,
                data,
            } = serde_json::from_str(&frame.next_chunk().unwrap()).unwrap()
            else {
                panic!("expected chunk")
            };
            assert_eq!(request_id, id);
            assert_eq!(index, expected);
            assert_eq!(last, expected == 1);
            assembled.push_str(&data);
            assert_eq!(outgoing.bytes.load(Ordering::Relaxed), text.len());
        }
        assert_eq!(assembled, text);
        drop(frame);
        assert_eq!(outgoing.bytes.load(Ordering::Relaxed), 0);
    }

    struct TestMessages(smol::channel::Receiver<QueuedFrame>);

    fn decode(frame: QueuedFrame) -> ServerMessage {
        serde_json::from_str(&frame.text).unwrap()
    }

    fn test_outbox() -> (Outbox, TestMessages) {
        let (tx, rx) = Outbox::bounded(128);
        (tx, TestMessages(rx))
    }

    #[test]
    fn legacy_workspace_saves_require_a_connection_local_observation() {
        use crate::workspace::{WorkspaceOperation, WorkspaceResult, execute_for_client};

        let root = std::env::temp_dir().join(format!("launcher-legacy-save-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("file");
        std::fs::write(&path, "original").unwrap();
        let hub = Arc::new(Hub::default());
        let (outgoing, _rx) = test_outbox();
        let mut reader = hub.event_sink(Uuid::nil(), Uuid::nil());
        reader.observed = Arc::downgrade(&outgoing.observed);
        execute_for_client(
            WorkspaceOperation::ReadTextFile {
                root: root.clone(),
                relative_path: "file".into(),
            },
            Some(&reader),
        )
        .unwrap();
        let save = |client: &EventSink, content: &str| {
            execute_for_client(
                WorkspaceOperation::WriteTextFile {
                    root: root.clone(),
                    relative_path: "file".into(),
                    content: content.to_owned(),
                    expected_version: None,
                },
                Some(client),
            )
        };
        assert!(save(&hub.event_sink(Uuid::nil(), Uuid::nil()), "blind").is_err());
        assert!(matches!(save(&reader, "edit"), Ok(WorkspaceResult::Ack)));
        assert!(save(&reader, "next").is_ok());
        std::fs::write(&path, "external").unwrap();
        assert!(save(&reader, "stale").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external");
        std::fs::remove_dir_all(root).unwrap();
    }

    impl TestMessages {
        fn recv_timeout(&self, timeout: Duration) -> Result<ServerMessage, ()> {
            smol::block_on(smol::future::or(
                async { self.0.recv().await.map(decode).map_err(|_| ()) },
                async {
                    smol::Timer::after(timeout).await;
                    Err(())
                },
            ))
        }

        fn recv(&self) -> Result<ServerMessage, ()> {
            self.recv_timeout(Duration::from_secs(1))
        }

        fn try_recv(&self) -> Result<ServerMessage, ()> {
            self.0.try_recv().map(decode).map_err(|_| ())
        }
    }

    #[derive(Default)]
    struct TestBackend {
        store_id: Option<Uuid>,
        runtimes: Mutex<HashMap<Uuid, Uuid>>,
    }

    impl Backend for TestBackend {
        fn store_id(&self) -> Option<Uuid> {
            self.store_id
        }

        fn handle(&self, request: Request, events: EventSink) -> anyhow::Result<ResponsePayload> {
            let session_id = request.session_id;
            let runtime_id = request.runtime_id;
            match request.command {
                Command::Start { .. } => {
                    self.runtimes.lock().insert(session_id, runtime_id);
                    events.send(WireDriverEvent::new("connected", json!({})))?;
                    Ok(ResponsePayload::Started {
                        supports_steer: true,
                    })
                }
                Command::AttachSession => Ok(ResponsePayload::SessionRuntime {
                    runtime_id: self.runtimes.lock().get(&session_id).copied(),
                    supports_steer: true,
                    pending_challenges: None,
                    subagents: None,
                }),
                Command::GetSettings => Ok(ResponsePayload::Settings {
                    settings: DaemonSettings::default(),
                }),
                Command::Prompt { prompt, .. } => {
                    events.send(WireDriverEvent::new("textDelta", json!(prompt)))?;
                    Ok(ResponsePayload::Ack)
                }
                Command::CloseSession => {
                    self.runtimes.lock().remove(&session_id);
                    Ok(ResponsePayload::Ack)
                }
                _ => Ok(ResponsePayload::Ack),
            }
        }
    }

    #[derive(Default)]
    struct TaskStateBackend {
        sessions: Mutex<Vec<AgentSession>>,
    }

    impl Backend for TaskStateBackend {
        fn handle(&self, request: Request, _events: EventSink) -> anyhow::Result<ResponsePayload> {
            match request.command {
                Command::SaveTaskState { sessions, .. } => {
                    let mut stored = self.sessions.lock();
                    for session in sessions {
                        if let Some(existing) =
                            stored.iter_mut().find(|existing| existing.id == session.id)
                        {
                            *existing = session;
                        } else {
                            stored.push(session);
                        }
                    }
                    Ok(ResponsePayload::TaskStateSaved {
                        sessions: stored.clone(),
                    })
                }
                Command::LoadTaskState => Ok(ResponsePayload::TaskState {
                    projects: Vec::new(),
                    sessions: self.sessions.lock().clone(),
                    default_cwd: PathBuf::from("/tmp"),
                    projectless_root: Some(PathBuf::from("/tmp/.launcher/projects")),
                    home_directory: None,
                }),
                _ => Ok(ResponsePayload::Ack),
            }
        }
    }

    #[test]
    fn bundled_web_ui_serves_routes_and_isolates_password_login() {
        use launcher_protocol::web_password::WebPassword;
        use std::io::{BufRead, BufReader, Read, Write};
        use tungstenite::client::IntoClientRequest;

        let directory = std::env::temp_dir().join(format!("launcher-web-ui-{}", Uuid::new_v4()));
        std::fs::create_dir_all(directory.join("assets")).unwrap();
        std::fs::write(directory.join("index.html"), "web shell").unwrap();
        std::fs::write(directory.join("assets/main.js"), "web asset").unwrap();
        let password = "a test password";
        let token = "native capability";
        let web =
            crate::WebUi::new(directory.clone(), WebPassword::from_password(password)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let done = stop.clone();
        let server = std::thread::spawn(move || {
            serve(
                listener,
                token.into(),
                Arc::new(TestBackend::default()),
                done,
                ServerOptions {
                    web_ui: Some(Arc::new(web)),
                    ..ServerOptions::default()
                },
            )
            .unwrap()
        });

        let check_get = |path: &str, status: &str, expected: &str| {
            let mut stream = TcpStream::connect(address).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let request =
                format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
            stream.write_all(request.as_bytes()).unwrap();

            // The body ends at Content-Length. A later read for TCP EOF can
            // report WSAECONNRESET even after a complete response on Windows.
            let mut reader = BufReader::new(stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                let n = reader
                    .read_line(&mut headers)
                    .unwrap_or_else(|e| panic!("GET {path}: {e}"));
                assert_ne!(n, 0, "truncated headers for GET {path}");
            }
            assert_eq!(headers.lines().next(), Some(status), "GET {path}");
            let length = format!("Content-Length: {}", expected.len());
            assert!(
                headers.lines().any(|line| line == length),
                "GET {path}: {headers}"
            );
            let mut body = vec![0; expected.len()];
            reader
                .read_exact(&mut body)
                .unwrap_or_else(|e| panic!("GET {path}: {e}"));
            assert_eq!(body, expected.as_bytes(), "GET {path}");
        };
        check_get("/", "HTTP/1.1 200 OK", "web shell");
        check_get("/settings/general", "HTTP/1.1 200 OK", "web shell");
        check_get("/assets/main.js", "HTTP/1.1 200 OK", "web asset");
        check_get("/assets/../index.html", "HTTP/1.1 404 Not Found", "");
        check_get("/missing", "HTTP/1.1 404 Not Found", "");

        let open = |path: &str, origin: &str| {
            let mut request = format!("ws://{address}{path}")
                .into_client_request()
                .unwrap();
            request
                .headers_mut()
                .insert(ORIGIN, origin.parse().unwrap());
            tungstenite::client(request, TcpStream::connect(address).unwrap())
        };
        let origin = format!("http://{address}");
        assert!(open("/web/v1", "https://unrelated.example").is_err());
        assert!(open("/v1", &origin).is_err());
        let login = |path: &str, secret: &str| {
            let (mut socket, _) = open(path, &origin).unwrap();
            write_json(
                &mut socket,
                &ClientMessage::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    token: secret.into(),
                    client_id: Uuid::new_v4(),
                    resume_from: Vec::new(),
                    resume_pages: None,
                    probe_only: None,
                    supports_resync: None,
                    expected_instance_id: None,
                    expected_store_id: None,
                    supports_chunks: None,
                    supports_provider_receipts: None,
                    supports_daemon_runtime: None,
                    transfer_only: None,
                },
            )
            .unwrap();
            serde_json::from_str::<ServerMessage>(socket.read().unwrap().to_text().unwrap())
                .unwrap()
        };
        assert!(matches!(
            login("/web/v1", password),
            ServerMessage::Hello {
                remembered_session: None,
                ..
            }
        ));
        let ServerMessage::Hello {
            remembered_session: Some(ticket),
            ..
        } = login("/web/v1?remember", password)
        else {
            panic!("remembered login did not issue a ticket");
        };
        assert!(matches!(
            login("/web/v1?resume", &ticket),
            ServerMessage::Hello {
                remembered_session: None,
                ..
            }
        ));
        assert!(matches!(
            login("/web/v1?resume", password),
            ServerMessage::Rejected { .. }
        ));
        assert!(DaemonClient::connect(&address.to_string(), ticket).is_err());
        assert!(matches!(
            login("/web/v1", token),
            ServerMessage::Rejected { .. }
        ));
        assert!(matches!(
            login("/web/v1", password),
            ServerMessage::Rejected { .. }
        )); // cooldown
        assert!(DaemonClient::connect(&address.to_string(), token.into()).is_ok());
        assert!(DaemonClient::connect(&address.to_string(), password.into()).is_err());

        stop.store(true, Ordering::Release);
        server.join().unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn task_state_revisions_notify_other_clients_only() {
        let hub = Hub::default();
        let (source_tx, source_rx) = test_outbox();
        let (source_id, _) = hub.subscribe(&[], source_tx);
        let (observer_tx, observer_rx) = test_outbox();
        hub.subscribe(&[], observer_tx);

        hub.task_state_changed(source_id, Vec::new());

        assert!(source_rx.try_recv().is_err());
        assert!(matches!(
            observer_rx.recv_timeout(Duration::from_secs(1)),
            Ok(ServerMessage::TaskStateChanged { revision: 1, .. })
        ));
    }

    #[test]
    fn hub_broadcasts_settings_and_quota_updates() {
        let hub = Hub::default();
        let (source_tx, source_rx) = test_outbox();
        let (source_id, _) = hub.subscribe(&[], source_tx);
        let (observer_tx, observer_rx) = test_outbox();
        hub.subscribe(&[], observer_tx);

        hub.settings_changed(Some(source_id));
        assert!(source_rx.try_recv().is_err());
        assert!(matches!(
            observer_rx.recv_timeout(Duration::from_secs(1)),
            Ok(ServerMessage::SettingsChanged { revision: 1 })
        ));

        hub.quota_updated(ProviderKind::Codex);
        for rx in [&source_rx, &observer_rx] {
            assert!(matches!(
                rx.recv_timeout(Duration::from_secs(1)),
                Ok(ServerMessage::QuotaUpdated {
                    provider: ProviderKind::Codex
                })
            ));
        }

        hub.provider_config_changed(source_id, ProviderKind::Claude);
        assert!(source_rx.try_recv().is_err());
        assert!(matches!(
            observer_rx.recv_timeout(Duration::from_secs(1)),
            Ok(ServerMessage::ProviderConfigChanged {
                provider: ProviderKind::Claude
            })
        ));

        hub.composer_drafts_changed(source_id);
        assert!(source_rx.try_recv().is_err());
        assert!(matches!(
            observer_rx.recv_timeout(Duration::from_secs(1)),
            Ok(ServerMessage::ComposerDraftsChanged { revision: 1 })
        ));

        let req_id = Uuid::new_v4();
        hub.cache_response(
            (req_id, None),
            &ResponseOutcome::Ok {
                payload: ResponsePayload::QuotaHistory {
                    samples: Vec::new(),
                    providers_with_data: None,
                },
            },
        );
        assert!(hub.cached_response((req_id, None)).is_none());
    }

    #[test]
    fn websocket_task_state_changes_reach_another_client() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let server_shutdown = shutdown.clone();
        let server = std::thread::spawn(move || {
            serve(
                listener,
                "secret".into(),
                Arc::new(TaskStateBackend::default()),
                server_shutdown,
                ServerOptions {
                    allow_shutdown: true,
                    ..ServerOptions::default()
                },
            )
            .unwrap()
        });

        let source = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        let observer = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        let source_revisions = source.subscribe_task_state();
        let observer_revisions = observer.subscribe_task_state();
        // The handshake can finish before the server registers its subscriber.
        // Complete the observer's initial load before another client publishes.
        assert!(matches!(
            observer
                .request(Uuid::nil(), Uuid::nil(), Command::LoadTaskState)
                .unwrap(),
            ResponsePayload::TaskState { .. }
        ));
        let session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        let session_id = session.id;

        assert!(matches!(
            source
                .request(
                    Uuid::nil(),
                    Uuid::nil(),
                    Command::SaveTaskState {
                        compact_ack: None,
                        projects: Vec::new(),
                        live_session_ids: vec![session_id],
                        sessions: vec![session],
                    },
                )
                .unwrap(),
            ResponsePayload::TaskStateSaved { .. }
        ));
        assert_eq!(
            observer_revisions.recv_timeout(Duration::from_secs(1)),
            Ok(1)
        );
        assert!(source_revisions.try_recv().is_err());
        let ResponsePayload::TaskState { sessions, .. } = observer
            .request(Uuid::nil(), Uuid::nil(), Command::LoadTaskState)
            .unwrap()
        else {
            panic!("expected daemon task state");
        };
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, session_id);

        // Streaming saves update transcript detail and `updated_at`,
        // but do not change anything rendered in another client's task
        // catalog. They must not trigger a list reload for every stream save.
        let mut updated = sessions[0].clone();
        updated.updated_at = updated.updated_at.saturating_add(1);
        let receipt = source
            .request(
                Uuid::nil(),
                Uuid::nil(),
                Command::SaveTaskState {
                    compact_ack: Some(true),
                    projects: Vec::new(),
                    live_session_ids: vec![session_id],
                    sessions: vec![updated],
                },
            )
            .unwrap();
        assert!(matches!(receipt, ResponsePayload::Ack));
        assert!(
            observer_revisions
                .recv_timeout(Duration::from_millis(100))
                .is_err()
        );

        // Older desktop clients use fire-and-forget notifications. They must
        // wake the other application without echoing back to the source.
        let second = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let second_id = second.id;
        observer
            .notify(
                Uuid::nil(),
                Uuid::nil(),
                Command::SaveTaskState {
                    compact_ack: None,
                    projects: Vec::new(),
                    live_session_ids: vec![session_id, second_id],
                    sessions: vec![second],
                },
            )
            .unwrap();
        assert_eq!(source_revisions.recv_timeout(Duration::from_secs(1)), Ok(2));
        assert!(observer_revisions.try_recv().is_err());
        let ResponsePayload::TaskState { sessions, .. } = source
            .request(Uuid::nil(), Uuid::nil(), Command::LoadTaskState)
            .unwrap()
        else {
            panic!("expected daemon task state");
        };
        assert_eq!(sessions.len(), 2);
        assert!(sessions.iter().any(|session| session.id == second_id));

        source.shutdown();
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_is_request_scoped_and_progress_is_private_to_the_updater() {
        use launcher_protocol::{ProviderUpdateFailure, ProviderUpdateStage::*};
        let root = std::env::temp_dir().join(format!("launcher-cancel-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let binary = root.join("test-client");
        crate::provider_maintenance::link_update_fixture(&binary);
        std::fs::write(binary.with_extension("wait"), "").unwrap();
        let provider = ProviderKind::Pi;
        let store = DaemonSettingsStore::open(root.join("settings.json")).unwrap();
        let mut settings = store.get();
        settings
            .provider_binary_overrides
            .insert(provider, binary.to_str().unwrap().into());
        store.replace(settings).unwrap();
        let backend = LauncherBackend::new(store, StateStore::daemon(root.join("app.db"))).unwrap();
        let hub = Arc::new(Hub::default());
        let (source, progress) = test_outbox();
        let (observer, other) = test_outbox();
        let (id, _) = hub.subscribe(&[], source);
        hub.subscribe(&[], observer);
        let submit = |request_id, command| {
            let mut sink = hub.event_sink(Uuid::nil(), Uuid::nil());
            sink.subscriber_id = Some(id);
            backend.handle(
                Request {
                    request_id,
                    session_id: Uuid::nil(),
                    runtime_id: Uuid::nil(),
                    command,
                },
                sink,
            )
        };
        let request = Uuid::new_v4();
        let command = Command::UpdateProviderClient {
            provider,
            expected_path: binary.clone(),
            report_progress: Some(true),
        };
        std::thread::scope(|scope| {
            let install = scope.spawn(|| submit(request, command.clone()));
            assert!(
                matches!(progress.recv_timeout(Duration::from_secs(30)).unwrap(),
                ServerMessage::ProviderUpdateProgress { request_id, stage: Installing } if request_id == request)
            );
            let deadline = std::time::Instant::now() + Duration::from_secs(4);
            while !binary.with_extension("started").exists() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(submit(Uuid::new_v4(), command.clone()).is_err());
            submit(
                Uuid::new_v4(),
                Command::CancelProviderUpdate {
                    provider,
                    update_request_id: request,
                },
            )
            .unwrap();
            assert!(
                matches!(progress.recv_timeout(Duration::from_secs(3)).unwrap(),
                ServerMessage::ProviderUpdateProgress { request_id, stage: Verifying } if request_id == request)
            );
            assert!(matches!(install.join().unwrap().unwrap(),
                ResponsePayload::ProviderUpdateFailed {
                    failure: ProviderUpdateFailure::Cancelled, version: Some(v), ..
                } if v == "1.2.3"));
        });
        assert!(other.try_recv().is_err());
        assert!(progress.try_recv().is_err());
        drop(backend);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn disabled_quota_commands_skip_probes_and_preserve_history_for_reenable() {
        let root = std::env::temp_dir().join(format!("launcher-quota-toggle-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("app.db");
        let provider = ProviderKind::Grok;
        let backend = LauncherBackend::new(
            DaemonSettingsStore::open(root.join("settings.json")).unwrap(),
            StateStore::daemon(db.clone()),
        )
        .unwrap();
        let hub = Arc::new(Hub::default());
        let request = |command| {
            backend
                .handle(
                    Request {
                        request_id: Uuid::new_v4(),
                        session_id: Uuid::nil(),
                        runtime_id: Uuid::nil(),
                        command,
                    },
                    hub.event_sink(Uuid::nil(), Uuid::nil()),
                )
                .unwrap()
        };
        let toggle = |enabled: bool| {
            let mut settings = DaemonSettings::default();
            if !enabled {
                settings.disabled_providers.push(provider);
            }
            let ResponsePayload::Settings { settings: base } = request(Command::GetSettings) else {
                panic!()
            };
            request(Command::PatchSettings { base, settings });
        };
        let samples = || match request(Command::LoadQuotaHistory { provider }) {
            ResponsePayload::QuotaHistory { samples, .. } => samples,
            other => panic!("unexpected history response: {other:?}"),
        };
        toggle(false);
        assert!(matches!(
            request(Command::FetchPlanUsage {
                provider,
                cli_version: None,
                binary_override: Some(root.join("missing-cli").to_string_lossy().into_owned()),
                force: false,
            }),
            ResponsePayload::PlanUsage { usage: None }
        ));
        assert!(samples().is_empty());
        assert!(!root.join("quota-history.db").exists());
        toggle(true);
        crate::quota_history::QuotaHistoryStore::for_state_path(&db)
            .record(
                &crate::provider_instance::quota_key(provider, None),
                Some(&crate::usage::PlanUsage {
                    banked_resets: Vec::new(),
                    plan_label: None,
                    windows: vec![],
                    balances: vec![],
                }),
            )
            .unwrap();
        toggle(false);
        assert!(samples().is_empty());
        toggle(true);
        assert_eq!(samples().len(), 1);
        drop(backend);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stale_projection_cannot_resurrect_a_removed_session() {
        let root = std::env::temp_dir().join(format!("launcher-remove-race-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let backend = LauncherBackend::new(
            DaemonSettingsStore::open(root.join("settings.json")).unwrap(),
            StateStore::daemon(root.join("app.db")),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let server_shutdown = shutdown.clone();
        let server = std::thread::spawn(move || {
            serve(
                listener,
                "secret".into(),
                Arc::new(backend),
                server_shutdown,
                ServerOptions {
                    allow_shutdown: true,
                    ..ServerOptions::default()
                },
            )
            .unwrap()
        });

        let stale_client = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        let remover = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        std::fs::create_dir_all(root.join("repo")).unwrap();
        let project = Project::from_path(root.join("repo"));
        let mut session = AgentSession::new(project.id, ProviderKind::Codex);
        session.begin_turn("persist me");
        stale_client
            .request(
                Uuid::nil(),
                Uuid::nil(),
                Command::SaveTaskState {
                    compact_ack: None,
                    projects: vec![project.clone()],
                    live_session_ids: vec![session.id],
                    sessions: vec![session.clone()],
                },
            )
            .unwrap();
        remover
            .request(session.id, Uuid::nil(), Command::RemoveSession)
            .unwrap();
        let ResponsePayload::TaskStateSaved { sessions } = stale_client
            .request(
                Uuid::nil(),
                Uuid::nil(),
                Command::SaveTaskState {
                    compact_ack: None,
                    projects: vec![project],
                    live_session_ids: vec![session.id],
                    sessions: vec![session],
                },
            )
            .unwrap()
        else {
            panic!("expected task-state save response");
        };
        assert!(sessions.is_empty());
        let ResponsePayload::TaskState { sessions, .. } = stale_client
            .request(Uuid::nil(), Uuid::nil(), Command::LoadTaskState)
            .unwrap()
        else {
            panic!("expected task state");
        };
        assert!(sessions.is_empty());

        stale_client.shutdown();
        server.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn external_stop_releases_idle_clients_and_incomplete_handshakes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let shutdown = stop.clone();
        let (finished, done) = bounded(1);
        let server = std::thread::spawn(move || {
            let result = serve(
                listener,
                "test-token".into(),
                Arc::new(TestBackend::default()),
                shutdown,
                ServerOptions::default(),
            );
            finished.send(result).unwrap();
        });
        let clients = [(); 2].map(|_| {
            let client = DaemonClient::connect(&address, "test-token".into()).unwrap();
            let events = client.subscribe_task_state();
            client
                .request(Uuid::nil(), Uuid::nil(), Command::GetSettings)
                .unwrap();
            (client, events)
        });
        // Hold another connection open between HTTP upgrade and ClientHello.
        let timeout = Duration::from_secs(2);
        let stream = TcpStream::connect(&address).unwrap();
        stream.set_read_timeout(Some(timeout)).unwrap();
        let (mut unauthenticated, _) =
            tungstenite::client(format!("ws://{address}/v1"), stream).unwrap();
        stop.store(true, Ordering::Release);
        done.recv_timeout(timeout).unwrap().unwrap();
        server.join().unwrap();
        for (client, events) in clients {
            assert_eq!(
                events.recv_timeout(timeout),
                Err(RecvTimeoutError::Disconnected)
            );
            assert!(client.is_disconnected());
        }
        let error = unauthenticated.read().unwrap_err();
        assert!(!matches!(error, tungstenite::Error::Io(ref e)
            if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)));
    }

    #[test]
    fn abrupt_disconnect_unregisters_without_waiting_for_another_event() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let hub = Arc::new(Hub::default());
        let server_hub = hub.clone();
        let server = std::thread::spawn(move || {
            let dispatcher = Arc::new(
                RequestDispatcher::new(Arc::new(TestBackend::default()), server_hub.clone())
                    .unwrap(),
            );
            let (tcp, _) = listener.accept().unwrap();
            handle_connection(
                (tcp.try_clone().unwrap(), Arc::new(tcp)),
                "test-token",
                dispatcher,
                server_hub,
                Arc::new(AtomicBool::new(false)),
                &ServerOptions::default(),
                &mut Diagnostic::new("connection.failed"),
            )
        });
        let (mut ws, _) = tungstenite::connect(format!("ws://{address}/v1")).unwrap();
        write_json(
            &mut ws,
            &ClientMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                token: "test-token".into(),
                client_id: Uuid::new_v4(),
                resume_from: vec![],
                resume_pages: None,
                probe_only: None,
                supports_resync: None,
                expected_instance_id: None,
                expected_store_id: None,
                supports_chunks: None,
                supports_provider_receipts: None,
                supports_daemon_runtime: None,
                transfer_only: None,
            },
        )
        .unwrap();
        assert!(matches!(ws.read(), Ok(Message::Text(_))));
        ws.send(Message::Ping(vec![1].into())).unwrap();
        assert!(matches!(ws.read(), Ok(Message::Pong(_))));
        assert_eq!(hub.state.lock().subscribers.len(), 1);
        drop(ws); // No WebSocket close frame.
        assert!(server.join().unwrap().is_err());
        assert!(hub.state.lock().subscribers.is_empty());
    }

    #[test]
    fn dedicated_transfers_authenticate_skip_replay_and_participate_in_drain() {
        use launcher_protocol::attachments::AttachmentUpload;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let hub = Arc::new(Hub::default());
        let dispatcher = Arc::new(
            RequestDispatcher::new(Arc::new(TestBackend::default()), hub.clone()).unwrap(),
        );
        let stopped = Arc::new(AtomicBool::new(false));
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        hub.begin_runtime(session_id, runtime_id, None);
        let emit = || {
            hub.emit(
                session_id,
                runtime_id,
                WireDriverEvent::new("textDelta", json!("private")),
            )
            .unwrap()
        };
        emit();
        let read = |socket: &mut WebSocket<TcpStream>| {
            serde_json::from_str::<ServerMessage>(socket.read().unwrap().to_text().unwrap())
                .unwrap()
        };
        let open = |token: &str| {
            let listener = listener.try_clone().unwrap();
            let hub = hub.clone();
            let dispatcher = dispatcher.clone();
            let stopped = stopped.clone();
            let server = std::thread::spawn(move || {
                let (tcp, _) = listener.accept().unwrap();
                handle_connection(
                    (tcp.try_clone().unwrap(), Arc::new(tcp)),
                    "test-token",
                    dispatcher,
                    hub,
                    stopped,
                    &ServerOptions {
                        allow_shutdown: true,
                        ..Default::default()
                    },
                    &mut Diagnostic::new("connection.failed"),
                )
            });
            let tcp = TcpStream::connect(address).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let (mut socket, _) = tungstenite::client(format!("ws://{address}/v1"), tcp).unwrap();
            write_json(
                &mut socket,
                &json!({
                    "type":"hello","token":token,"clientId":Uuid::new_v4(),
                    "protocolVersion":PROTOCOL_VERSION,"transferOnly":true,
                }),
            )
            .unwrap();
            let hello = read(&mut socket);
            (server, socket, hello)
        };
        let (bad, _, reply) = open("wrong-token");
        assert!(matches!(reply, ServerMessage::Rejected { .. }));
        bad.join().unwrap().unwrap();
        assert!(dispatcher.maintenance("inspect").unwrap().is_empty());
        let (server, mut socket, hello) = open("test-token");
        assert!(
            matches!(hello, ServerMessage::Hello{ capabilities:Some(c),.. }
            if c.iter().any(|name| name == "dedicatedTransfers"))
        );
        assert!(hub.state.lock().subscribers.is_empty());
        assert_eq!(
            dispatcher.maintenance("drain").unwrap(),
            ["connectedClient:1"]
        );
        emit();
        let request_id = Uuid::new_v4();
        // Reusing an ordinary RPC's id must not return its unrelated data.
        hub.cache_response(
            (request_id, None),
            &ResponseOutcome::Ok {
                payload: ResponsePayload::Cursor {
                    cursor: Some(json!("private")),
                },
            },
        );
        for command in [
            Command::ReadBlob {
                reference: "blob".into(),
            },
            Command::StoreBlob {
                mime_type: "text/plain".into(),
                bytes: vec![1],
            },
            Command::ReadAttachment {
                reference: "attachment".into(),
                path: "fixture".into(),
            },
            Command::ImportAttachment {
                name: "fixture".into(),
                upload: AttachmentUpload::File {
                    data_base64: "AQ==".into(),
                },
            },
        ] {
            write_json(
                &mut socket,
                &ClientMessage::Request(Request {
                    request_id,
                    session_id,
                    runtime_id,
                    command,
                }),
            )
            .unwrap();
            assert!(matches!(read(&mut socket),ServerMessage::Response{
                request_id:id, outcome: ResponseOutcome::Ok{payload:ResponsePayload::Ack}
            } if id==request_id));
        }
        write_json(
            &mut socket,
            &ClientMessage::Request(Request {
                request_id: Uuid::new_v4(),
                session_id,
                runtime_id,
                command: Command::GetSettings,
            }),
        )
        .unwrap();
        assert!(matches!(read(&mut socket), ServerMessage::Rejected { .. }));
        drop(socket);
        server.join().unwrap().unwrap();
        let (server, mut socket, _) = open("test-token");
        write_json(&mut socket, &ClientMessage::Shutdown).unwrap();
        assert!(matches!(read(&mut socket), ServerMessage::Rejected { .. }));
        drop(socket);
        server.join().unwrap().unwrap();
        assert!(!stopped.load(Ordering::Acquire));
        assert!(dispatcher.maintenance("drain").unwrap().is_empty());
        let (server, _, reply) = open("test-token");
        assert!(matches!(reply, ServerMessage::Rejected { .. }));
        server.join().unwrap().unwrap();
        dispatcher.maintenance("resume").unwrap();
        let slots: Vec<_> = (0..MAX_CONNECTIONS / 4)
            .map(|_| dispatcher.transfer().unwrap())
            .collect();
        assert!(dispatcher.transfer().is_err());
        drop(slots);
        assert!(dispatcher.maintenance("inspect").unwrap().is_empty());
    }

    #[test]
    fn authenticated_probe_reports_the_running_executable_and_epoch() {
        use launcher_client::ProbeError;
        use launcher_protocol::{DaemonIdentity, InstallationKind};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let done = stop.clone();
        let server = std::thread::spawn(move || {
            serve(
                listener,
                "test-token".into(),
                Arc::new(TestBackend::default()),
                done,
                ServerOptions {
                    identity: Some(DaemonIdentity {
                        instance_id: None,
                        release_version: "1.2.3".into(),
                        build_id: Some("build-abc".into()),
                        installation_kind: InstallationKind::Standalone,
                    }),
                    ..ServerOptions::default()
                },
            )
            .unwrap();
        });
        let probe = |token| DaemonClient::probe(&address, token, Duration::from_secs(3));
        assert_eq!(probe("bad-token"), Err(ProbeError::Authentication));
        let info = probe("test-token").unwrap();
        assert_eq!(info.protocol_version, 9);
        assert_eq!(info.daemon_version, "1.2.3");
        assert_eq!(info.release_version.as_deref(), Some("1.2.3"));
        assert_eq!(info.build_id.as_deref(), Some("build-abc"));
        assert_eq!(info.installation_kind, Some(InstallationKind::Standalone));
        assert_eq!(
            info.capabilities,
            [
                "daemonInfo",
                "providerReceipts",
                "daemonRuntime",
                "compactTaskAck",
                "conditionalDrafts",
                "workspaceReceipts",
                "hostWorkspace",
                "hostFilePicker",
                "conditionalSettings",
                "guardedDiscard",
                "guardedCommit",
                "versionedFiles",
                "editorDrafts",
                "pagedResume",
                "sessionHeads",
                "subagentHistory",
                "resyncRequired",
                "responseChunks",
                "operationReview",
                "dedicatedTransfers",
                "pathTransfers",
                #[cfg(unix)]
                "terminalV2",
            ]
        );
        assert!(info.epoch.is_some());
        let client = DaemonClient::connect(&address, "test-token".into()).unwrap();
        assert_eq!(client.daemon_info(), &info);
        stop.store(true, Ordering::Release);
        server.join().unwrap();
    }

    #[test]
    fn websocket_round_trip_sequences_provider_events() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let server_shutdown = shutdown.clone();
        let server = std::thread::spawn(move || {
            serve(
                listener,
                "secret".into(),
                Arc::new(TestBackend::default()),
                server_shutdown,
                ServerOptions {
                    allow_shutdown: true,
                    ..ServerOptions::default()
                },
            )
            .unwrap()
        });

        assert!(
            DaemonClient::connect(&address.to_string(), "wrong-secret".into()).is_err(),
            "the server must reject a client before it can issue requests"
        );
        let client = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        let response = client
            .request(
                session_id,
                runtime_id,
                Command::Start {
                    options: WireDriverStartOptions {
                        provider: "codex".into(),
                        binary: PathBuf::from("codex"),
                        cwd: PathBuf::from("."),
                        mode: "fullAccess".into(),
                        model: None,
                        reasoning_effort: None,
                        service_tier: None,
                        context_window: None,
                        agent_preset: None,
                        computer_use_enabled: false,
                        provider_cursor: None,
                    },
                },
            )
            .unwrap();
        assert!(matches!(
            response,
            ResponsePayload::Started {
                supports_steer: true
            }
        ));
        // Start can emit before a refreshed app discovers and subscribes to
        // the daemon-owned runtime. The client must retain that replay.
        let events = client.subscribe(session_id, runtime_id);
        let event = events.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(event.runtime_id, runtime_id);
        assert_eq!(event.sequence, 1);
        assert_eq!(event.event.kind, "connected");

        client.shutdown();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(1)),
            Err(RecvTimeoutError::Disconnected)
        ));
        server.join().unwrap();
    }

    #[test]
    fn late_client_attaches_to_replay_and_live_runtime_events() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let server_shutdown = shutdown.clone();
        let server = std::thread::spawn(move || {
            serve(
                listener,
                "secret".into(),
                Arc::new(TestBackend::default()),
                server_shutdown,
                ServerOptions {
                    allow_shutdown: true,
                    ..ServerOptions::default()
                },
            )
            .unwrap()
        });

        let source = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        let source_events = source.subscribe(session_id, runtime_id);
        source
            .request(
                session_id,
                runtime_id,
                Command::Start {
                    options: WireDriverStartOptions {
                        provider: "codex".into(),
                        binary: PathBuf::from("codex"),
                        cwd: PathBuf::from("."),
                        mode: "fullAccess".into(),
                        model: None,
                        reasoning_effort: None,
                        service_tier: None,
                        context_window: None,
                        agent_preset: None,
                        computer_use_enabled: false,
                        provider_cursor: None,
                    },
                },
            )
            .unwrap();
        assert_eq!(
            source_events
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .event
                .kind,
            "connected"
        );

        let late = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        assert!(matches!(
            late.request(session_id, Uuid::nil(), Command::AttachSession)
                .unwrap(),
            ResponsePayload::SessionRuntime {
                runtime_id: Some(attached),
                supports_steer: true,
                ..
            } if attached == runtime_id
        ));
        let late_events = late.subscribe(session_id, runtime_id);
        let replayed = late_events.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(replayed.sequence, 1);
        assert_eq!(replayed.event.kind, "connected");

        // A replacement socket can fail after receiving replay but before
        // the runtime forwarder has completed its attachment.
        let between = DaemonClient::connect_with_resume(
            &address.to_string(),
            "secret".into(),
            late.last_sequences(),
        )
        .unwrap();
        between
            .request(session_id, Uuid::nil(), Command::AttachSession)
            .unwrap();
        source
            .request(
                session_id,
                runtime_id,
                Command::Prompt {
                    context: None,
                    prompt: "streamed from the first client".into(),
                    turn_id: None,
                    message_id: None,
                },
            )
            .unwrap();
        for events in [&source_events, &late_events] {
            let live = events.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(live.sequence, 2);
            assert_eq!(live.event.kind, "textDelta");
            assert_eq!(live.event.payload, json!("streamed from the first client"));
        }

        // The reply is ordered behind the event on this socket.
        between
            .request(session_id, Uuid::nil(), Command::AttachSession)
            .unwrap();
        let resume = between.last_sequences();
        drop(between);
        let resumed =
            DaemonClient::connect_with_resume(&address.to_string(), "secret".into(), resume)
                .unwrap();
        let recovered = resumed.subscribe(session_id, runtime_id);
        resumed
            .request(session_id, Uuid::nil(), Command::AttachSession)
            .unwrap();
        assert_eq!(recovered.try_recv().unwrap().sequence, 2);
        assert!(recovered.try_recv().is_err());
        assert_eq!(resumed.last_sequences()[0].sequence, 2);

        source
            .request(session_id, runtime_id, Command::CloseSession)
            .unwrap();
        let after_close = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        assert!(matches!(
            after_close
                .request(session_id, Uuid::nil(), Command::AttachSession)
                .unwrap(),
            ResponsePayload::SessionRuntime {
                runtime_id: None,
                supports_steer: true,
                ..
            }
        ));
        let stale_events = after_close.subscribe(session_id, runtime_id);
        assert!(
            stale_events
                .recv_timeout(Duration::from_millis(100))
                .is_err(),
            "an explicitly closed runtime must not replay into future clients"
        );

        source.shutdown();
        server.join().unwrap();
    }

    #[test]
    fn remote_supervisor_reconnects_without_losing_the_daemon_runtime() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        // Keep the address reserved between servers. If the first listener is
        // dropped before the replacement binds, a parallel test can claim the
        // newly freed ephemeral port and make this test fail with AddrInUse.
        let replacement_listener = listener.try_clone().unwrap();
        let address = listener.local_addr().unwrap();
        // Two listener epochs share the same backend. Advertise its identity
        // so the supervisor can distinguish this restart from a new database.
        let store_id = Uuid::new_v4();
        let backend = Arc::new(TestBackend {
            store_id: Some(store_id),
            ..TestBackend::default()
        });
        let first_shutdown = Arc::new(AtomicBool::new(false));
        let first_server = {
            let backend = backend.clone();
            let shutdown = first_shutdown.clone();
            std::thread::spawn(move || {
                serve(
                    listener,
                    "secret".into(),
                    backend,
                    shutdown,
                    ServerOptions::default(),
                )
                .unwrap()
            })
        };

        let supervisor = DaemonSupervisor::connect(&address.to_string(), "secret".into()).unwrap();
        let clients = supervisor.subscribe_clients();
        let initial = clients.recv_timeout(Duration::from_secs(1)).unwrap();
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        initial
            .request(
                session_id,
                runtime_id,
                Command::Start {
                    options: WireDriverStartOptions {
                        provider: "codex".into(),
                        binary: PathBuf::from("codex"),
                        cwd: PathBuf::from("."),
                        mode: "fullAccess".into(),
                        model: None,
                        reasoning_effort: None,
                        service_tier: None,
                        context_window: None,
                        agent_preset: None,
                        computer_use_enabled: false,
                        provider_cursor: None,
                    },
                },
            )
            .unwrap();

        first_shutdown.store(true, Ordering::Release);
        first_server.join().unwrap();

        let second_shutdown = Arc::new(AtomicBool::new(false));
        let second_server = {
            let backend = backend.clone();
            let shutdown = second_shutdown.clone();
            std::thread::spawn(move || {
                serve(
                    replacement_listener,
                    "secret".into(),
                    backend,
                    shutdown,
                    ServerOptions::default(),
                )
                .unwrap()
            })
        };

        let replacement = clients.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!initial.same_connection(&replacement));
        assert_ne!(initial.daemon_info().epoch, replacement.daemon_info().epoch);
        assert_eq!(initial.daemon_info().store_id, Some(store_id));
        assert_eq!(replacement.daemon_info().store_id, Some(store_id));
        assert!(matches!(
            replacement
                .request(session_id, Uuid::nil(), Command::AttachSession)
                .unwrap(),
            ResponsePayload::SessionRuntime {
                runtime_id: Some(attached),
                supports_steer: true,
                ..
            } if attached == runtime_id
        ));

        second_shutdown.store(true, Ordering::Release);
        second_server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn idle_terminals_do_not_intercept_unrelated_child_exits() {
        use crate::terminal::{DaemonTerminal, PtyEvent};

        // Isolate process-wide signal state and put a hard deadline around
        // the regression: a full signal socket can block even the test runner.
        const PROBE: &str = "LAUNCHER_IDLE_TERMINAL_PROBE";
        if std::env::var_os(PROBE).is_none() {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "server::tests::idle_terminals_do_not_intercept_unrelated_child_exits",
                    "--nocapture",
                ])
                .env(PROBE, "1")
                .env_remove("USER")
                .env_remove("HOME");
            let result = crate::command_env::run_capture(&mut command, Duration::from_secs(10))
                .expect("idle terminals stalled the process during SIGCHLD delivery");
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }

        fn handler() -> libc::sighandler_t {
            let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
            assert_eq!(
                unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut action) },
                0
            );
            action.sa_sigaction
        }

        let original = handler();
        let (tx, rx) = bounded(2);
        let mut terminals = Vec::new();
        for _ in 0..2 {
            let tx = tx.clone();
            terminals.push(
                DaemonTerminal::open_with_shell(
                    &std::env::temp_dir(),
                    80,
                    24,
                    Box::new(move |event| {
                        if let PtyEvent::Exited(code) = event {
                            tx.try_send(code).unwrap();
                        }
                    }),
                    terminal_test_shell(
                        r#"read -r line && [ -t 0 ] && [ -t 1 ] && [ -t 2 ] &&
                           [ -n "$USER" ] && [ -n "$HOME" ] &&
                           [ "$TERM" = xterm-256color ] && [ "$COLORTERM" = truecolor ] &&
                           [ "$(stty size </dev/tty)" = "35 97" ] && exit 17"#,
                    ),
                )
                .unwrap(),
            );
        }
        // Deliver synchronously to avoid coalescing. This exceeds the 8 KiB
        // socket buffer observed on macOS without spawning thousands of jobs.
        for _ in 0..16_384 {
            assert_eq!(unsafe { libc::raise(libc::SIGCHLD) }, 0);
        }
        assert_eq!(handler(), original);
        for terminal in &terminals {
            terminal.resize(97, 35).unwrap();
            terminal.write(b"done\r".to_vec()).unwrap();
        }
        for _ in 0..2 {
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), Some(17));
        }
        drop(terminals);
        // This isolated process created only the two PTY children.
        assert_eq!(
            unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[cfg(unix)]
    #[test]
    fn dropping_an_idle_terminal_does_not_wait_for_output() {
        let root = std::env::temp_dir().join(format!("launcher-terminal-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let terminal = crate::terminal::DaemonTerminal::open_with_shell(
            &root,
            80,
            24,
            Box::new(|_| {}),
            terminal_test_shell("while IFS= read -r line; do :; done"),
        )
        .unwrap();
        let (dropped, finished) = bounded(1);
        std::thread::spawn(move || {
            drop(terminal);
            let _ = dropped.send(());
        });

        assert!(
            finished.recv_timeout(Duration::from_secs(3)).is_ok(),
            "dropping an idle daemon terminal blocked on its output reader"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn terminal_paste_survives_a_slow_reader_without_repeating_bytes() {
        use crate::terminal::{DaemonTerminal, PtyEvent};

        let (tx, rx) = unbounded();
        let terminal = DaemonTerminal::open_with_shell(
            &std::env::temp_dir(),
            80,
            24,
            Box::new(move |event| {
                if let PtyEvent::Output(bytes) = event {
                    let _ = tx.send(bytes.to_vec());
                }
            }),
            terminal_test_shell("stty raw -echo; printf ready; sleep 2; exec cat"),
        )
        .unwrap();
        let mut received = Vec::new();
        while received.len() < 5 {
            received.extend(rx.recv_timeout(Duration::from_secs(3)).unwrap());
        }
        assert_eq!(received, b"ready");
        let paste: Vec<u8> = (0..=255).cycle().take(64 * 1024).collect();
        terminal.write(paste.clone()).unwrap();
        let mut received = Vec::new();
        while received.len() < paste.len() {
            received.extend(rx.recv_timeout(Duration::from_secs(3)).unwrap());
        }
        assert!(received == paste, "unexpected terminal paste contents");
    }

    #[cfg(unix)]
    #[test]
    fn terminal_shutdown_reaps_during_input_and_reports_failure_only_to_writer() {
        let root = std::env::temp_dir().join(format!("launcher-terminal-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let backend = Arc::new(
            LauncherBackend::new(
                DaemonSettingsStore::open(root.join("settings.json")).unwrap(),
                StateStore::daemon(root.join("app.db")),
            )
            .unwrap()
            .with_terminal_shell(terminal_test_shell(
                r#"trap '' HUP
                   stty raw -echo
                   printf '%s\n' "$$"
                   dd bs=1 count=1 >/dev/null 2>&1
                   printf busy
                   exec sleep 15"#,
            )),
        );
        let hub = Arc::new(Hub::default());
        let (outgoing, inbox) = test_outbox();
        let (id, _) = hub.subscribe(&[], outgoing.clone());
        let (other, observer) = test_outbox();
        hub.subscribe(&[], other);
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        let request = |command| Request {
            request_id: Uuid::nil(),
            session_id,
            runtime_id,
            command,
        };
        let mut sink = hub.event_sink(session_id, runtime_id);
        sink.subscriber_id = Some(id);
        backend
            .handle(
                request(Command::CreateTerminal {
                    cwd: root.clone(),
                    cols: 80,
                    rows: 24,
                }),
                sink,
            )
            .unwrap();
        let read_until = |marker: &[u8]| {
            let mut bytes = Vec::new();
            while !bytes.ends_with(marker) {
                let ServerMessage::Event(event) =
                    inbox.recv_timeout(Duration::from_secs(3)).unwrap()
                else {
                    panic!("expected terminal event");
                };
                if event.event.kind == "terminalOutput" {
                    bytes.extend(
                        base64::engine::general_purpose::STANDARD
                            .decode(event.event.payload["data"].as_str().unwrap())
                            .unwrap(),
                    );
                }
            }
            bytes
        };
        let pid: libc::pid_t = String::from_utf8(read_until(b"\n"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let write = request(Command::WriteTerminal {
            data: vec![b'x'; 64 * 1024],
        });
        let worker = backend.clone();
        let writer = std::thread::spawn(move || {
            process_request(write, outgoing, id, worker, hub, Duration::ZERO)
        });
        // The child proves the write is underway, then refuses further data
        // and ignores the normal hangup signal.
        read_until(b"busy");
        let started = std::time::Instant::now();
        backend.shutdown();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        let (handled, _) = writer.join().unwrap();
        assert!(matches!(handled, HandledRequest::Failed));
        let ServerMessage::Event(event) = inbox.recv().unwrap() else {
            panic!("expected input failure");
        };
        assert_eq!(event.event.kind, "terminalError");
        assert!(
            event
                .event
                .payload
                .as_str()
                .unwrap()
                .contains("/65536 input bytes")
        );
        assert!(observer.try_recv().is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn terminal_shell_exit_is_detected_while_a_descendant_keeps_writing() {
        use crate::terminal::{DaemonTerminal, PtyEvent};

        let (tx, rx) = std::sync::mpsc::channel();
        let terminal = DaemonTerminal::open_with_shell(
            &std::env::temp_dir(),
            80,
            24,
            Box::new(move |event| {
                if let PtyEvent::Exited(code) = event {
                    let _ = tx.send(code);
                }
            }),
            terminal_test_shell(
                r#"trap '' HUP
                (i=0; while [ "$i" -lt 80 ]; do
                    printf '.' || break
                    sleep 0.05
                    i=$((i + 1))
                done) &
                exit 13"#,
            ),
        )
        .unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), Some(13));
        drop(terminal);
    }

    #[cfg(unix)]
    #[test]
    fn terminal_lag_releases_writer_without_losing_control_traffic_or_history() {
        let root = std::env::temp_dir().join(format!("launcher-terminal-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let backend = LauncherBackend::new(
            DaemonSettingsStore::open(root.join("settings.json")).unwrap(),
            StateStore::daemon(root.join("app.db")),
        )
        .unwrap()
        .with_terminal_shell(terminal_test_shell(
            "printf 'marker\\n'; while IFS= read -r line; do :; done",
        ));
        let hub = Arc::new(Hub::default());
        let (outgoing, inbox) = test_outbox();
        let (id, _) = hub.subscribe(&[], outgoing.clone());
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        let submit = |command| {
            let mut sink = hub.event_sink(session_id, runtime_id);
            sink.subscriber_id = Some(id);
            backend.handle(
                Request {
                    request_id: Uuid::new_v4(),
                    session_id,
                    runtime_id,
                    command,
                },
                sink,
            )
        };
        let read = |kind: &str| {
            let ServerMessage::Event(event) = inbox.recv_timeout(Duration::from_secs(3)).unwrap()
            else {
                panic!("expected terminal event")
            };
            assert_eq!(event.event.kind, kind);
            event.event.payload
        };
        // Reserve the budget for another terminal on this socket.
        outgoing
            .terminal_bytes
            .store(TERMINAL_QUEUE_BUDGET, Ordering::Relaxed);
        submit(Command::CreateTerminal {
            cwd: root.clone(),
            cols: 80,
            rows: 24,
        })
        .unwrap();
        read("terminalAttached");
        read("terminalReady");
        read("terminalLagged");
        assert!(!outgoing.messages.is_closed());
        assert!(submit(Command::WriteTerminal { data: vec![b'x'] }).is_err());
        outgoing.terminal_bytes.store(0, Ordering::Relaxed);
        submit(Command::AttachTerminal {
            after_sequence: u64::MAX,
            claim_if_free: true,
            take_control: false,
        })
        .unwrap();
        let attached = read("terminalAttached");
        assert_eq!(attached["writable"], true);
        assert_eq!(attached["gap"], true);
        let replay = read("terminalOutput");
        assert_eq!(replay["replay"], true);
        let data = base64::engine::general_purpose::STANDARD
            .decode(replay["data"].as_str().unwrap())
            .unwrap();
        assert!(data.starts_with(b"marker"));
        read("terminalReady");
        assert_eq!(outgoing.terminal_bytes.load(Ordering::Relaxed), 0);
        submit(Command::CloseTerminal).unwrap();
        drop(backend);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn websocket_terminal_v2_reattaches_without_respawn_and_enforces_one_writer() {
        let root = std::env::temp_dir().join(format!("launcher-terminal-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let backend = Arc::new(
            LauncherBackend::new(
                DaemonSettingsStore::open(root.join("settings.json")).unwrap(),
                StateStore::daemon(root.join("app.db")),
            )
            .unwrap()
            .with_terminal_shell(terminal_test_shell(
                r#"printf 'ready\n'
               while IFS= read -r line; do
                 case "$line" in
                    end) exit 7 ;;
                    save) saved=survived ;;
                 esac
                 printf 'result=%s:%s\n' "$saved" "$line"
               done"#,
            )),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let shutdown = Arc::new(AtomicBool::new(false));
        let server_shutdown = shutdown.clone();
        let server_backend = backend.clone();
        let server = std::thread::spawn(move || {
            serve(
                listener,
                "secret".into(),
                server_backend,
                server_shutdown,
                ServerOptions::default(),
            )
            .unwrap()
        });
        let connect = || DaemonClient::connect(&address, "secret".into()).unwrap();
        let first = connect();
        let second = connect();
        let id = Uuid::new_v4();
        let run = Uuid::new_v4();
        let first_subscription = first.subscribe_terminal(id, run).unwrap();
        let a = first_subscription.events();
        let second_subscription = second.subscribe_terminal(id, run).unwrap();
        let b = second_subscription.events();
        let read = |events: &Receiver<SequencedEvent>, kind: &str| {
            let event = events.recv_timeout(Duration::from_secs(3)).unwrap().event;
            assert_eq!(event.kind, kind);
            event.payload
        };
        let create = || Command::CreateTerminal {
            cwd: root.clone(),
            cols: 80,
            rows: 24,
        };
        let attach = |after_sequence, take_control| Command::AttachTerminal {
            after_sequence,
            take_control,
            claim_if_free: true,
        };
        let write = |s: &str| Command::WriteTerminal {
            data: format!("{s}\r").into_bytes(),
        };
        let list = |client: &DaemonClient, cwd: PathBuf| {
            let ResponsePayload::TerminalList { terminals } = client
                .request(Uuid::nil(), Uuid::nil(), Command::ListTerminals { cwd })
                .unwrap()
            else {
                panic!("expected terminal list")
            };
            terminals
        };
        assert!(
            first
                .daemon_info()
                .capabilities
                .iter()
                .any(|s| s == "terminalV2")
        );
        assert!(second.request(id, run, attach(0, false)).is_err());
        first.request(id, run, create()).unwrap();
        assert_eq!(read(a, "terminalAttached")["writable"], true);
        assert_eq!(read(a, "terminalReady")["sequence"], 0);
        terminal_output_until_line(a, b"ready");
        assert!(b.is_empty(), "unattached clients received shell output");
        assert!(list(&second, root.join("other")).is_empty());
        assert!(list(&second, root.clone())[0].has_writer);
        first.request(id, run, write("save")).unwrap();
        terminal_output_until_line(a, b"result=survived:save");

        // Neither the old open command nor a duplicate create can replace the shell.
        assert!(
            second
                .request(
                    id,
                    run,
                    Command::OpenTerminal {
                        cwd: root.clone(),
                        cols: 80,
                        rows: 24,
                    }
                )
                .is_err()
        );
        assert!(second.request(id, Uuid::new_v4(), create()).is_err());
        second.request(id, run, create()).unwrap();
        let attached = read(b, "terminalAttached");
        assert_eq!(attached["writable"], false);
        assert_eq!(attached["gap"], false);
        let replay = read(b, "terminalOutput");
        assert_eq!(replay["replay"], true);
        let cursor = read(b, "terminalReady")["sequence"].as_u64().unwrap();
        assert_eq!(replay["sequence"], cursor);
        for command in [
            write("blocked"),
            Command::ResizeTerminal { cols: 1, rows: 1 },
            Command::CloseTerminal,
            Command::SetTerminalKeepAlive { keep_alive: true },
        ] {
            assert!(second.request(id, run, command).is_err());
        }
        second.request(id, run, attach(cursor, true)).unwrap();
        assert_eq!(read(b, "terminalAttached")["writable"], true);
        assert_eq!(read(b, "terminalReady")["sequence"], cursor);
        assert_eq!(read(a, "terminalControl")["writable"], false);
        assert!(first.request(id, run, write("blocked")).is_err());
        first.request(id, run, Command::DetachTerminal).unwrap();
        second
            .request(
                id,
                run,
                Command::ResizeTerminal {
                    cols: 101,
                    rows: 38,
                },
            )
            .unwrap();
        assert_eq!(read(b, "terminalControl")["cols"], 101);
        second
            .request(id, run, Command::SetTerminalKeepAlive { keep_alive: true })
            .unwrap();
        assert_eq!(read(b, "terminalControl")["keepAlive"], true);
        second.request(id, run, write("check")).unwrap();
        terminal_output_until_line(b, b"result=survived:check");
        assert!(a.is_empty());
        drop(second_subscription);
        drop(second); // socket loss, not an explicit detach
        let until = std::time::Instant::now() + Duration::from_secs(3);
        while list(&first, root.clone())[0].has_writer {
            assert!(std::time::Instant::now() < until, "writer was not released");
            std::thread::sleep(Duration::from_millis(10));
        }
        first.request(id, run, attach(cursor, false)).unwrap();
        let state = read(a, "terminalAttached");
        assert_eq!(state["writable"], true);
        assert_eq!(state["keepAlive"], true);
        assert_eq!(state["cols"], 101);
        let delta = read(a, "terminalOutput");
        assert_eq!(delta["firstSequence"], cursor + 1);
        assert_eq!(read(a, "terminalReady")["sequence"], delta["sequence"]);
        first.request(id, run, write("end")).unwrap();
        loop {
            let event = a.recv_timeout(Duration::from_secs(3)).unwrap().event;
            if event.kind == "terminalExited" {
                assert_eq!(event.payload["closed"], false);
                assert_eq!(event.payload["exitCode"], 7);
                break;
            }
            assert_eq!(event.kind, "terminalOutput");
        }
        assert!(
            !backend
                .maintenance_blockers()
                .iter()
                .any(|(name, _)| *name == "activeTerminals")
        );
        let ended = list(&first, root.clone());
        assert!(ended[0].exited && !ended[0].keep_alive && !ended[0].has_writer);
        first.request(id, run, attach(0, false)).unwrap();
        let attached = read(a, "terminalAttached");
        assert_eq!(attached["writable"], false);
        assert_eq!(attached["keepAlive"], false);
        assert_eq!(read(a, "terminalOutput")["replay"], true);
        read(a, "terminalReady");
        let replayed_exit = read(a, "terminalExited");
        assert_eq!(replayed_exit["closed"], false);
        assert_eq!(replayed_exit["exitCode"], 7);
        first.request(id, run, Command::CloseTerminal).unwrap();
        assert_eq!(read(a, "terminalExited")["closed"], true);
        assert!(list(&first, root.clone()).is_empty());
        assert!(first.request(id, run, attach(0, true)).is_err());
        assert!(first.last_sequences().is_empty());
        shutdown.store(true, Ordering::Release);
        server.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn websocket_terminal_round_trip_streams_input_and_output() {
        websocket_terminal_round_trip(false);
    }

    #[cfg(unix)]
    #[test]
    fn websocket_terminal_close_does_not_wait_for_a_shell_ignoring_hangup() {
        websocket_terminal_round_trip(true);
    }

    #[cfg(unix)]
    fn terminal_test_shell(script: &str) -> crate::terminal::Shell {
        // Do not load the developer's or CI runner's login files, prompt
        // plugins, or terminal capability queries in a transport test.
        crate::terminal::Shell {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
        }
    }

    #[cfg(unix)]
    fn websocket_terminal_round_trip(ignore_hangup: bool) {
        let root = std::env::temp_dir().join(format!("launcher-terminal-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let backend = LauncherBackend::new(
            DaemonSettingsStore::open(root.join("settings.json")).unwrap(),
            StateStore::daemon(root.join("app.db")),
        )
        .unwrap()
        .with_terminal_shell(terminal_test_shell(&format!(
            "{}\nprintf 'ready:%s\\n' \"$$\"\nwhile IFS= read -r line; do printf 'received:%s\\n' \"$line\"; done",
            if ignore_hangup { "trap '' HUP" } else { ":" },
        )));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let server_shutdown = shutdown.clone();
        let server = std::thread::spawn(move || {
            serve(
                listener,
                "secret".into(),
                Arc::new(backend),
                server_shutdown,
                ServerOptions {
                    allow_shutdown: true,
                    ..ServerOptions::default()
                },
            )
            .unwrap()
        });

        let client = DaemonClient::connect(&address.to_string(), "secret".into()).unwrap();
        let terminal_id = Uuid::new_v4();
        let subscription = client.subscribe_terminal(terminal_id, terminal_id).unwrap();
        let events = subscription.events();
        assert!(matches!(
            client
                .request(
                    terminal_id,
                    terminal_id,
                    Command::OpenTerminal {
                        cwd: root.clone(),
                        cols: 80,
                        rows: 24,
                    },
                )
                .unwrap(),
            ResponsePayload::Ack
        ));
        // Wait until the shell has installed its signal handler. Receiving
        // local echo alone does not prove that shell startup has completed.
        let ready = terminal_output_until(events, b"\n");
        let child_pid: libc::pid_t = String::from_utf8_lossy(&ready)
            .trim()
            .strip_prefix("ready:")
            .unwrap()
            .parse()
            .unwrap();
        client
            .request(
                terminal_id,
                terminal_id,
                Command::WriteTerminal {
                    data: b"launcher-terminal-round-trip\r".to_vec(),
                },
            )
            .unwrap();

        // The response prefix is absent from the input, so a PTY echo cannot
        // satisfy this assertion before the child has actually read it.
        terminal_output_until(events, b"received:launcher-terminal-round-trip");

        let (closed, finished) = bounded(1);
        let closing_client = client.clone();
        let close = std::thread::spawn(move || {
            let _ = closed.send(closing_client.request(
                terminal_id,
                terminal_id,
                Command::CloseTerminal,
            ));
        });
        let result = finished.recv_timeout(Duration::from_secs(3));
        if result.is_err() {
            // Clean up the fixture even when shutdown regresses, and fail
            // here instead of waiting for the client's 120-second timeout.
            unsafe {
                libc::kill(child_pid, libc::SIGKILL);
            }
        }
        client.shutdown();
        server.join().unwrap();
        close.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(
            matches!(result, Ok(Ok(ResponsePayload::Ack))),
            "closing daemon terminal did not complete: {result:?}"
        );
    }

    #[cfg(unix)]
    fn terminal_output_until_line(events: &Receiver<SequencedEvent>, marker: &[u8]) -> Vec<u8> {
        terminal_output_until_matching(events, |output| {
            output
                .windows(marker.len())
                .enumerate()
                .any(|(start, window)| {
                    window == marker && output[start + marker.len()..].contains(&b'\n')
                })
        })
    }

    #[cfg(unix)]
    fn terminal_output_until(events: &Receiver<SequencedEvent>, marker: &[u8]) -> Vec<u8> {
        terminal_output_until_matching(events, |output| {
            output.windows(marker.len()).any(|window| window == marker)
        })
    }

    #[cfg(unix)]
    fn terminal_output_until_matching(
        events: &Receiver<SequencedEvent>,
        matched: impl Fn(&[u8]) -> bool,
    ) -> Vec<u8> {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut output = Vec::new();
        let mut seen_events = Vec::new();
        while std::time::Instant::now() < deadline && !matched(&output) {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let Ok(event) = events.recv_timeout(remaining) else {
                break;
            };
            seen_events.push(event.event.kind.clone());
            if event.event.kind != "terminalOutput" {
                continue;
            }
            let data = event.event.payload["data"].as_str().unwrap();
            output.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .unwrap(),
            );
        }
        assert!(
            matched(&output),
            "daemon terminal did not return the shell marker; events={seen_events:?}, output={}",
            String::from_utf8_lossy(&output)
        );
        output
    }

    #[test]
    fn retired_commands_can_be_rejected_without_timing_out_an_older_client() {
        let id = Uuid::new_v4();
        let mut frame = json!({
            "type": "request", "requestId": id,
            "sessionId": Uuid::new_v4(), "runtimeId": Uuid::nil(),
            "command": {"type": "workspace", "operation": {
                "type": "captureTurnStart", "cwd": "/tmp",
                "session_id": Uuid::new_v4(), "turn_count": 1
            }}
        });
        assert!(serde_json::from_value::<ClientMessage>(frame.clone()).is_err());
        assert_eq!(unsupported_request_id(&frame.to_string()), Some(id));
        frame["requestId"] = json!(Uuid::nil());
        assert_eq!(unsupported_request_id(&frame.to_string()), None);
    }

    #[test]
    fn nil_request_ids_execute_without_responses_or_cache_entries() {
        let (outgoing, responses) = test_outbox();
        let hub = Arc::new(Hub::default());
        let handled = handle_request(
            Request {
                request_id: Uuid::nil(),
                session_id: Uuid::nil(),
                runtime_id: Uuid::nil(),
                command: Command::GetSettings,
            },
            outgoing,
            0,
            Arc::new(TestBackend::default()),
            hub.clone(),
        );

        assert!(matches!(handled, HandledRequest::Succeeded));
        assert!(responses.try_recv().is_err());
        assert!(hub.cached_response((Uuid::nil(), None)).is_none());
    }

    #[test]
    fn browser_origins_are_denied_unless_explicitly_allowed() {
        let request = HandshakeRequest::builder()
            .uri("/v1")
            .header(ORIGIN, "https://app.launcher.test")
            .body(())
            .unwrap();
        let response = HandshakeResponse::new(());
        assert_eq!(
            validate_handshake(&request, response, &HashSet::new())
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );

        let allowed = HashSet::from(["https://app.launcher.test".to_owned()]);
        assert!(validate_handshake(&request, HandshakeResponse::new(()), &allowed).is_ok());
        let native = HandshakeRequest::builder().uri("/v1").body(()).unwrap();
        assert!(validate_handshake(&native, HandshakeResponse::new(()), &HashSet::new()).is_ok());

        let react_native = HandshakeRequest::builder()
            .uri("/v1")
            .header(ORIGIN, "http://192.168.0.114:34125")
            .header(NATIVE_CLIENT_HEADER, NATIVE_CLIENT_HEADER_VALUE)
            .body(())
            .unwrap();
        assert!(
            validate_handshake(&react_native, HandshakeResponse::new(()), &HashSet::new()).is_ok()
        );

        let forged_native = HandshakeRequest::builder()
            .uri("/v1")
            .header(ORIGIN, "https://attacker.example")
            .header(NATIVE_CLIENT_HEADER, "browser")
            .body(())
            .unwrap();
        assert_eq!(
            validate_handshake(&forged_native, HandshakeResponse::new(()), &HashSet::new())
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn daemon_tokens_require_an_exact_match() {
        assert!(token_matches("secret", "secret"));
        assert!(!token_matches("secret", "Secret"));
        assert!(!token_matches("secret", "secret-extra"));
    }

    #[cfg(unix)]
    #[test]
    fn provider_restart_replaces_the_process_and_resumes_the_same_codex_thread() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = std::env::temp_dir().join(format!("launcher-restart-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let binary = root.join("codex");
        std::fs::write(&binary, include_str!("driver/fixtures/codex_fork.sh")).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let settings = DaemonSettingsStore::open(root.join("settings.json")).unwrap();
        let mut config = settings.get();
        config.provider_binary_overrides.insert(
            launcher_protocol::model::ProviderKind::Codex,
            binary.to_string_lossy().into_owned(),
        );
        settings.replace(config).unwrap();
        let backend = Arc::new(
            LauncherBackend::new(settings, StateStore::daemon(root.join("app.db"))).unwrap(),
        );
        let hub = Arc::new(Hub::default());
        let (tx, rx) = test_outbox();
        hub.subscribe(&[], tx);
        let session_id = Uuid::new_v4();
        let request = |runtime_id, command| {
            let (_, outcome) = process_request(
                Request {
                    request_id: Uuid::new_v4(),
                    session_id,
                    runtime_id,
                    command,
                },
                test_outbox().0,
                1,
                backend.clone(),
                hub.clone(),
                Duration::ZERO,
            );
            match outcome {
                ResponseOutcome::Ok { payload } => Ok(payload),
                ResponseOutcome::Error { error } => Err(error),
            }
        };
        let start = |id, options| request(id, Command::Start { options });
        let cursor = json!({"provider": "codex", "threadId": "thread-original"});
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        for id in [first, second] {
            let options = WireDriverStartOptions {
                binary: binary.clone(),
                cwd: root.clone(),
                provider_cursor: Some(cursor.clone()),
                ..test_start_options()
            };
            if id == second {
                // A rejected start must not force other clients off a healthy
                // runtime or retire its journal before the replacement exists.
                let mut invalid = options.clone();
                invalid.provider = "unknown".into();
                for (candidate, start_options) in [(second, invalid), (first, options.clone())] {
                    assert!(start(candidate, start_options).is_err());
                    assert!(
                        matches!(request(Uuid::nil(), Command::AttachSession).unwrap(),
                        ResponsePayload::SessionRuntime { runtime_id: Some(rid), .. } if rid == first)
                    );
                    let state = hub.state.lock();
                    assert_eq!(state.active_runtimes.get(&session_id), Some(&first));
                    assert!(state.journal.runtimes.contains_key(&(session_id, first)));
                }
            }
            assert!(matches!(
                start(id, options).unwrap(),
                ResponsePayload::Started { .. }
            ));
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let message = rx
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .unwrap();
                if let ServerMessage::Event(event) = message
                    && event.runtime_id == id
                    && event.event.kind == "connected"
                {
                    assert_eq!(event.event.payload, cursor);
                    break;
                }
            }
        }
        request(first, Command::CloseSession).unwrap();
        assert!(
            matches!(request(Uuid::nil(), Command::AttachSession).unwrap(),
            ResponsePayload::SessionRuntime { runtime_id: Some(id), .. } if id == second)
        );
        request(second, Command::CloseSession).unwrap();
        drop(backend);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn replaced_runtime_ignores_late_events_from_the_old_generation() {
        let hub = Arc::new(Hub::default());
        let session_id = Uuid::new_v4();
        let old_runtime_id = Uuid::new_v4();
        let new_runtime_id = Uuid::new_v4();
        let (outgoing, events) = test_outbox();
        hub.subscribe(&[], outgoing);

        hub.begin_runtime(session_id, old_runtime_id, Some(1));
        let old_sink = hub.event_sink(session_id, old_runtime_id);
        old_sink
            .send(WireDriverEvent::new("old", serde_json::Value::Null))
            .unwrap();
        assert!(matches!(
            events.recv().unwrap(),
            ServerMessage::Event(event) if event.runtime_id == old_runtime_id
        ));

        let (source_tx, source_events) = test_outbox();
        let (source, mut replay) = hub.subscribe(&[], source_tx);
        // Drain the source's replay before checking the replacement broadcast.
        assert!(matches!(
            decode(replay.pop_front().unwrap()),
            ServerMessage::Event(_)
        ));
        hub.begin_runtime(session_id, new_runtime_id, Some(source));
        assert!(matches!(
            events.try_recv(),
            Ok(ServerMessage::Event(event)) if event.runtime_id == old_runtime_id
                && event.sequence == 2 && event.event.kind == "processExited"
        ));
        assert!(source_events.try_recv().is_err());
        old_sink
            .send(WireDriverEvent::new("stale", serde_json::Value::Null))
            .unwrap();
        hub.event_sink(session_id, new_runtime_id)
            .send(WireDriverEvent::new("new", serde_json::Value::Null))
            .unwrap();

        let ServerMessage::Event(event) = events.recv().unwrap() else {
            panic!("expected a daemon event");
        };
        assert_eq!(event.runtime_id, new_runtime_id);
        assert_eq!(event.sequence, 1);
        assert_eq!(event.event.kind, "new");
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn negotiated_receipts_keep_sequences_and_stream_phases_for_live_and_replaying_peers() {
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        let sink = fixture_sink(session_id, runtime_id);
        let hub = &sink.hub;
        let subscribe = |receipts| {
            let (mut peer, events) = test_outbox();
            peer.provider_receipts = receipts;
            let (_, replay) = hub.subscribe(&[], peer);
            (events, replay)
        };
        let (legacy, _) = subscribe(false);
        let (modern, _) = subscribe(true);
        let kinds = [
            "reasoningDelta",
            "requestResolved",
            "steerReceipt",
            "accessModeAdjusted",
            "steerUnconfirmed",
            "reasoningDelta",
        ];
        for kind in kinds {
            sink.send(WireDriverEvent::new(kind, json!("original")))
                .unwrap();
        }
        for (live, receipts) in [(legacy, false), (modern, true)] {
            let (_, mut replay) = subscribe(receipts);
            for (index, kind) in kinds.iter().enumerate() {
                let ServerMessage::Event(frame) = live.recv().unwrap() else {
                    panic!()
                };
                assert_eq!(frame.sequence, (index + 1) as u64);
                assert_eq!(
                    (frame.session_id, frame.runtime_id, frame.epoch),
                    (session_id, runtime_id, hub.epoch)
                );
                let ServerMessage::Event(prior) = decode(replay.pop_front().unwrap()) else {
                    panic!()
                };
                assert_eq!(
                    serde_json::to_value(&prior).unwrap(),
                    serde_json::to_value(&frame).unwrap()
                );
                if receipts || *kind == "reasoningDelta" {
                    assert_eq!(frame.event.kind, *kind);
                    assert_eq!(frame.event.payload, json!("original"));
                } else {
                    assert!(
                        matches!(launcher_protocol::event_from_wire(frame.event).unwrap(),
                        crate::model::DriverEvent::BackgroundWork(crate::model::BackgroundWorkEvent::OutputDelta { key, delta })
                        if delta.is_empty() && key.provider_id.is_empty())
                    );
                }
            }
            assert!(replay.is_empty());
        }
    }

    #[test]
    fn replay_cursor_from_an_old_daemon_epoch_does_not_hide_new_events() {
        let hub = Arc::new(Hub::default());
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        hub.begin_runtime(session_id, runtime_id, None);
        hub.event_sink(session_id, runtime_id)
            .send(WireDriverEvent::new("new-daemon", serde_json::Value::Null))
            .unwrap();

        let (outgoing, _events) = test_outbox();
        let (_, mut replay) = hub.subscribe(
            &[ReplayCursor {
                session_id,
                runtime_id,
                epoch: Uuid::nil(),
                sequence: u64::MAX,
            }],
            outgoing,
        );

        let ServerMessage::Event(event) = decode(replay.pop_front().unwrap()) else {
            panic!("expected the new daemon event to replay");
        };
        assert_eq!(event.epoch, hub.epoch);
        assert_eq!(event.sequence, 1);
    }

    #[test]
    fn replay_gap_invalidates_only_stale_clients_and_preserves_the_live_queue() {
        let hub = Arc::new(Hub::default());
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        hub.begin_runtime(session_id, runtime_id, None);
        let sink = hub.event_sink(session_id, runtime_id);
        for _ in 0..=MAX_REPLAY_EVENTS_PER_RUNTIME {
            sink.send(WireDriverEvent::new("textDelta", json!("x")))
                .unwrap();
        }
        let (stale, live) = Outbox::bounded(1);
        let (_, mut replay) = hub.subscribe(&[], stale);
        assert_eq!(replay.len(), MAX_REPLAY_EVENTS_PER_RUNTIME + 1);
        assert!(
            matches!(decode(replay.pop_front().unwrap()), ServerMessage::Event(e) if e.sequence == 2)
        );
        assert!(matches!(
            decode(replay.pop_back().unwrap()),
            ServerMessage::TaskStateChanged { session_ids, .. } if session_ids == [session_id]
        ));
        let (current, _) = test_outbox();
        let (_, complete) = hub.subscribe(
            &[ReplayCursor {
                session_id,
                runtime_id,
                epoch: hub.epoch,
                sequence: 1,
            }],
            current,
        );
        assert_eq!(complete.len(), MAX_REPLAY_EVENTS_PER_RUNTIME);
        assert!(live.is_empty());
        sink.send(WireDriverEvent::new("textDelta", json!("y")))
            .unwrap();
        assert!(
            matches!(decode(live.try_recv().unwrap()), ServerMessage::Event(e)
            if e.sequence == MAX_REPLAY_EVENTS_PER_RUNTIME as u64 + 2)
        );
        hub.end_runtime(session_id, Some(runtime_id));
        assert_eq!(hub.state.lock().journal.bytes, 0);
    }

    #[test]
    fn journal_byte_limits_evict_oldest_data_within_and_across_runtimes() {
        let mut journal = ReplayJournal::default();
        let text: Utf8Bytes = "x".repeat(1024 * 1024).into();
        let frame = || EventFrame {
            text: text.clone(),
            legacy: None,
        };
        let first = (Uuid::new_v4(), Uuid::new_v4());
        for sequence in 1..=10 {
            journal.push(first, sequence, frame());
        }
        assert!(journal.bytes <= MAX_REPLAY_BYTES_PER_RUNTIME);
        assert!(journal.runtimes[&first].evicted_through > 0);
        for _ in 0..MAX_REPLAY_BYTES / text.len() {
            journal.push((Uuid::new_v4(), Uuid::new_v4()), 1, frame());
        }
        assert!(journal.bytes <= MAX_REPLAY_BYTES);
        assert_eq!(journal.runtimes[&first].evicted_through, 10);
        assert!(journal.runtimes[&first].entries.is_empty());
    }

    #[test]
    fn live_queue_byte_limit_applies_before_message_limit_and_releases_on_drop() {
        let (outgoing, events) = Outbox::bounded(128);
        let text: Utf8Bytes = "x".repeat(1024 * 1024).into();
        for _ in 0..MAX_QUEUED_BYTES_PER_SUBSCRIBER / text.len() {
            assert!(outgoing.enqueue(text.clone()));
        }
        assert!(!outgoing.enqueue(text));
        assert!(events.is_closed());
        while let Ok(frame) = events.try_recv() {
            drop(frame);
        }
        assert_eq!(outgoing.bytes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn subscriber_that_cannot_keep_up_is_kicked_and_removed() {
        let hub = Arc::new(Hub::default());
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        // Capacity one and no drainer: the second queued message overflows.
        let (outgoing, events) = Outbox::bounded(1);
        let events = TestMessages(events);
        hub.subscribe(&[], outgoing);
        hub.begin_runtime(session_id, runtime_id, None);
        let sink = hub.event_sink(session_id, runtime_id);

        sink.send(WireDriverEvent::new("one", serde_json::Value::Null))
            .unwrap();
        // Nobody drains, so a second queued message overflows: the subscriber
        // is dropped from the hub and its connection is told to close.
        sink.send(WireDriverEvent::new("two", serde_json::Value::Null))
            .unwrap();
        assert!(events.0.is_closed());
        assert!(hub.state.lock().subscribers.is_empty());

        assert!(matches!(
            events.try_recv(),
            Ok(ServerMessage::Event(event)) if event.event.kind == "one"
        ));
        assert!(events.try_recv().is_err());
        sink.send(WireDriverEvent::new("three", serde_json::Value::Null))
            .unwrap();
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn retrying_attach_reads_the_current_runtime_instead_of_a_stale_receipt() {
        let hub = Arc::new(Hub::default());
        let backend = Arc::new(TestBackend::default());
        let request_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        for runtime in [Uuid::new_v4(), Uuid::new_v4()] {
            backend.runtimes.lock().insert(session_id, runtime);
            let (_, outcome) = process_request(
                Request {
                    request_id,
                    session_id,
                    runtime_id: Uuid::nil(),
                    command: Command::AttachSession,
                },
                test_outbox().0,
                1,
                backend.clone(),
                hub.clone(),
                Duration::ZERO,
            );
            assert!(matches!(outcome, ResponseOutcome::Ok {
                payload: ResponsePayload::SessionRuntime { runtime_id: Some(id), .. }
            } if id == runtime));
        }
    }

    #[test]
    fn read_snapshots_bypass_the_cache_but_both_save_receipts_are_idempotent() {
        let hub = Arc::new(Hub::default());
        let backend = Arc::new(TaskStateBackend::default());
        for payload in [
            ResponsePayload::TaskState {
                projects: Vec::new(),
                sessions: Vec::new(),
                default_cwd: PathBuf::new(),
                projectless_root: None,
                home_directory: None,
            },
            ResponsePayload::Session { session: None },
        ] {
            let id = Uuid::new_v4();
            hub.cache_response((id, None), &ResponseOutcome::Ok { payload });
            assert!(hub.cached_response((id, None)).is_none());
        }
        for compact_ack in [None, Some(true)] {
            let (outgoing, responses) = test_outbox();
            let request_id = Uuid::new_v4();
            for replay in [false, true] {
                let request = Request {
                    request_id,
                    session_id: Uuid::nil(),
                    runtime_id: Uuid::nil(),
                    command: Command::SaveTaskState {
                        projects: Vec::new(),
                        live_session_ids: Vec::new(),
                        sessions: Vec::new(),
                        compact_ack,
                    },
                };
                let handled =
                    handle_request(request, outgoing.clone(), 0, backend.clone(), hub.clone());
                assert_eq!(matches!(handled, HandledRequest::Cached), replay);
                let ServerMessage::Response {
                    outcome: ResponseOutcome::Ok { payload },
                    ..
                } = responses.recv().unwrap()
                else {
                    panic!("expected a successful save");
                };
                match compact_ack {
                    Some(true) => assert!(matches!(payload, ResponsePayload::Ack)),
                    _ => assert!(matches!(payload, ResponsePayload::TaskStateSaved { .. })),
                }
            }
        }
    }

    #[test]
    fn response_cache_evicts_oversized_and_byte_budget_exceeding_outcomes() {
        let hub = Hub::default();
        let oversized_id = Uuid::new_v4();
        let oversized = ResponseOutcome::Ok {
            payload: ResponsePayload::Cursor {
                cursor: Some(serde_json::Value::String(
                    "x".repeat(MAX_CACHED_RESPONSE_BYTES + 1),
                )),
            },
        };
        hub.cache_response((oversized_id, None), &oversized);
        // A single outcome larger than the whole byte budget is never
        // retained; retrying the request runs it again instead of pinning a
        // >64 MB payload in daemon memory.
        assert!(hub.cached_response((oversized_id, None)).is_none());

        let kept_id = Uuid::new_v4();
        hub.cache_response(
            (kept_id, None),
            &ResponseOutcome::Ok {
                payload: ResponsePayload::Ack,
            },
        );
        assert!(hub.cached_response((kept_id, None)).is_some());
        assert!(hub.cached_response((oversized_id, None)).is_none());
    }

    struct BlockingProbeBackend {
        probe_started: Sender<()>,
        release_probe: Receiver<()>,
    }

    impl Backend for BlockingProbeBackend {
        fn handle(&self, request: Request, _: EventSink) -> anyhow::Result<ResponsePayload> {
            if matches!(request.command, Command::ProbeProvider { .. }) {
                self.probe_started.send(()).unwrap();
                self.release_probe.recv().unwrap();
            }
            Ok(ResponsePayload::Ack)
        }
    }

    #[test]
    fn idle_workers_do_not_retain_the_backend() {
        let backend = Arc::new(TestBackend::default());
        let weak = Arc::downgrade(&backend);
        let dispatcher = RequestDispatcher::new(backend, Arc::new(Hub::default())).unwrap();
        drop(dispatcher);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn online_daemon_runtime_clears_legacy_owner_without_waiting_for_socket_close() {
        let hub = Arc::new(Hub::default());
        let (legacy, _old_rx) = test_outbox();
        let (mut modern, _new_rx) = test_outbox();
        modern.daemon_runtime = true;
        let (old, _) = hub.subscribe(&[], legacy);
        let (new, _) = hub.subscribe(&[], modern);
        let mut sink = hub.event_sink(Uuid::new_v4(), Uuid::new_v4());
        sink.is_prompt_request = true;
        sink.begin_runtime().commit();
        for (peer, ready) in [(old, false), (new, true), (old, false)] {
            sink.subscriber_id = Some(peer);
            sink.claim_prompt_owner();
            assert_eq!(sink.can_resume_queue(), ready);
        }
    }

    #[test]
    fn shutdown_does_not_turn_owner_disconnect_into_an_offline_submission() {
        let hub = Arc::new(Hub::default());
        let (outgoing, _responses) = test_outbox();
        let (owner, _) = hub.subscribe(&[], outgoing);
        let mut sink = hub.event_sink(Uuid::new_v4(), Uuid::new_v4());
        sink.subscriber_id = Some(owner);
        sink.is_prompt_request = true;
        sink.begin_runtime().commit();
        sink.claim_prompt_owner();
        assert!(!sink.can_resume_queue());

        drop(Subscription {
            id: owner,
            hub: &hub,
        });
        assert!(sink.can_resume_queue());
        hub.shutdown.store(true, Ordering::Release);
        hub.disconnect_all();
        assert!(!sink.can_resume_queue());
    }

    #[test]
    fn overlapping_scans_share_one_worker_and_reply_to_each_subscriber() {
        let (probe_started, started) = unbounded();
        let (release, release_probe) = unbounded();
        let dispatcher = RequestDispatcher::new(
            Arc::new(BlockingProbeBackend {
                probe_started,
                release_probe,
            }),
            Arc::new(Hub::default()),
        )
        .unwrap();
        let probe = || Command::ProbeProvider {
            provider: ProviderKind::Codex,
            binary_override: None,
            discover_models: false,
            probe_version: false,
        };
        let dispatch = |command| {
            let (outgoing, responses) = test_outbox();
            let request_id = Uuid::new_v4();
            let request = Request {
                request_id,
                session_id: Uuid::nil(),
                runtime_id: Uuid::nil(),
                command,
            };
            dispatcher.dispatch(request, outgoing, 0, 128).unwrap();
            move || {
                assert!(matches!(responses.recv().unwrap(),
                ServerMessage::Response { request_id: id, outcome: ResponseOutcome::Ok { .. } } if id == request_id))
            }
        };
        let first = dispatch(probe());
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        let others = (0..dispatch::BACKGROUND_WORKERS)
            .map(|_| dispatch(probe()))
            .collect::<Vec<_>>();
        // This also uses the background pool. It must finish before the
        // blocked scan is released, even with more subscribers than workers.
        dispatch(Command::Workspace {
            operation: crate::workspace::WorkspaceOperation::ReadTextFile {
                root: PathBuf::from("test"),
                relative_path: PathBuf::from("readme"),
            },
        })();
        assert!(started.try_recv().is_err());
        release.send(()).unwrap();
        first();
        for receive in others {
            receive();
        }
        let fresh = dispatch(probe());
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        release.send(()).unwrap();
        fresh();
    }

    #[test]
    fn mutation_receipts_join_inflight_or_completed_writes_without_replaying() {
        use crate::workspace::{WorkspaceOperation, WorkspaceResult};

        struct HeldCheckout(Sender<()>, Receiver<()>);
        impl Backend for HeldCheckout {
            fn handle(&self, request: Request, _: EventSink) -> anyhow::Result<ResponsePayload> {
                assert!(matches!(
                    request.command,
                    Command::Workspace {
                        operation: WorkspaceOperation::CheckoutBranch { .. }
                    }
                ));
                self.0.send(()).unwrap();
                self.1.recv_timeout(Duration::from_secs(3)).unwrap();
                Ok(ResponsePayload::Workspace {
                    result: WorkspaceResult::Ack,
                })
            }
        }

        let (entered, started) = unbounded();
        let (release, wait) = unbounded();
        let dispatcher =
            RequestDispatcher::new(Arc::new(HeldCheckout(entered, wait)), Arc::default()).unwrap();
        let dispatch = |request_id, operation| {
            let (outgoing, responses) = test_outbox();
            let request = Request {
                request_id,
                session_id: Uuid::nil(),
                runtime_id: Uuid::nil(),
                command: Command::Workspace { operation },
            };
            dispatcher.dispatch(request, outgoing, 0, 128).unwrap();
            responses
        };
        let id = Uuid::new_v4();
        let original = dispatch(
            id,
            WorkspaceOperation::CheckoutBranch {
                cwd: "repo".into(),
                repository: None,
                branch: "new".into(),
                create: true,
            },
        );
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(original);
        let lookup = |request_id| {
            dispatch(
                Uuid::new_v4(),
                WorkspaceOperation::AwaitMutation { request_id },
            )
        };
        let follower = lookup(id);
        assert!(follower.try_recv().is_err());
        release.send(()).unwrap();
        let check = |responses: TestMessages| {
            assert!(matches!(
                responses.recv().unwrap(),
                ServerMessage::Response {
                    outcome: ResponseOutcome::Ok {
                        payload: ResponsePayload::Workspace {
                            result: WorkspaceResult::Ack
                        }
                    },
                    ..
                }
            ))
        };
        check(follower);
        check(lookup(id));
        assert!(matches!(
            lookup(Uuid::new_v4()).recv().unwrap(),
            ServerMessage::Response {
                outcome: ResponseOutcome::Error { .. },
                ..
            }
        ));
        assert!(started.try_recv().is_err());
    }

    #[test]
    fn saturated_probes_do_not_block_settings_or_session_hydration() {
        let (outgoing, responses) = test_outbox();
        let (probe_started, started) = unbounded();
        let (release, release_probe) = unbounded();
        let dispatcher = RequestDispatcher::new(
            Arc::new(BlockingProbeBackend {
                probe_started,
                release_probe,
            }),
            Arc::new(Hub::default()),
        )
        .unwrap();
        let dispatch = |request_id, command, bytes| {
            dispatcher.dispatch(
                Request {
                    request_id,
                    session_id: Uuid::nil(),
                    runtime_id: Uuid::nil(),
                    command,
                },
                outgoing.clone(),
                0,
                bytes,
            )
        };
        let probe = || Command::ProbeProvider {
            provider: ProviderKind::Codex,
            binary_override: Some(Uuid::new_v4().to_string()),
            discover_models: false,
            probe_version: false,
        };
        for _ in 0..dispatch::BACKGROUND_WORKERS {
            dispatch(Uuid::new_v4(), probe(), 20 * 1024 * 1024).unwrap();
            started.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        // The bytes of running jobs remain charged, even with an empty queue.
        let overflow = Uuid::new_v4();
        dispatch(overflow, probe(), 8 * 1024 * 1024).unwrap();
        assert!(matches!(responses.recv().unwrap(),
            ServerMessage::Response { request_id, outcome: ResponseOutcome::Error { .. } } if request_id == overflow));
        assert!(dispatch(Uuid::nil(), probe(), 8 * 1024 * 1024).is_err());
        for command in [
            Command::ApplyComposerDraftChanges {
                changes: Vec::new(),
            },
            Command::GetSettings,
            Command::CancelProviderUpdate {
                provider: ProviderKind::Codex,
                update_request_id: Uuid::new_v4(),
            },
            Command::HydrateSession {
                session_id: Uuid::new_v4(),
            },
        ] {
            let id = Uuid::new_v4();
            dispatch(id, command, 128).unwrap();
            assert!(matches!(responses.recv().unwrap(),
                ServerMessage::Response { request_id, outcome: ResponseOutcome::Ok { .. } } if request_id == id));
        }
        for _ in 0..dispatch::BACKGROUND_WORKERS {
            release.send(()).unwrap();
            responses.recv().unwrap();
        }
    }

    struct RuntimeOrderingBackend {
        blocked_session_id: Uuid,
        handled: Sender<(Uuid, &'static str)>,
        release_start: Receiver<()>,
    }

    impl Backend for RuntimeOrderingBackend {
        fn handle(&self, request: Request, _: EventSink) -> anyhow::Result<ResponsePayload> {
            let command = match request.command {
                Command::Start { .. } => {
                    self.handled.send((request.session_id, "start")).unwrap();
                    if request.session_id == self.blocked_session_id {
                        self.release_start.recv().unwrap();
                    }
                    return Ok(ResponsePayload::Started {
                        supports_steer: true,
                    });
                }
                Command::Prompt { .. } => "prompt",
                Command::CloseSession => "close",
                _ => "other",
            };
            self.handled.send((request.session_id, command)).unwrap();
            Ok(ResponsePayload::Ack)
        }
    }

    #[test]
    fn desktop_maintenance_requires_child_control_and_counts_unseen_work() -> anyhow::Result<()> {
        struct Busy;
        impl Backend for Busy {
            fn handle(&self, _: Request, _: EventSink) -> anyhow::Result<ResponsePayload> {
                Ok(ResponsePayload::Ack)
            }
            fn maintenance_blockers(&self) -> Vec<(&'static str, usize)> {
                vec![
                    ("activeTerminals", 2),
                    ("activeTurns", 1),
                    ("pendingWrites", 1),
                ]
            }
        }
        let owner = Uuid::new_v4();
        let public = Uuid::new_v4();
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let hub = Arc::new(Hub::default());
        let dispatcher = Arc::new(RequestDispatcher::new(Arc::new(Busy), hub.clone())?);
        let stopped = Arc::new(AtomicBool::new(false));
        let open = || -> anyhow::Result<_> {
            let listener = listener.try_clone()?;
            let dispatcher = dispatcher.clone();
            let hub = hub.clone();
            let stopped = stopped.clone();
            let server = std::thread::spawn(move || {
                let (tcp, _) = listener.accept()?;
                handle_connection(
                    (tcp.try_clone()?, Arc::new(tcp)),
                    &public.to_string(),
                    dispatcher,
                    hub,
                    stopped,
                    &ServerOptions {
                        desktop_control: Some(owner),
                        ..Default::default()
                    },
                    &mut Diagnostic::new("connection.failed"),
                )
            });
            let tcp = TcpStream::connect(address)?;
            tcp.set_read_timeout(Some(Duration::from_secs(3)))?;
            let (socket, _) = tungstenite::client(format!("ws://{address}/v1"), tcp)?;
            Ok((socket, server))
        };
        let (mut socket, server) = open()?;
        write_json(
            &mut socket,
            &json!({ "maintenance": "shutdown", "token": public }),
        )?;
        assert!(server.join().unwrap().is_err());
        assert!(!stopped.load(Ordering::Acquire));
        let (mut socket, server) = open()?;
        write_json(
            &mut socket,
            &json!({
                "type":"hello", "token": public, "clientId":Uuid::new_v4(), "protocolVersion": PROTOCOL_VERSION
            }),
        )?;
        assert!(matches!(
            serde_json::from_str::<ServerMessage>(socket.read()?.to_text()?)?,
            ServerMessage::Hello { .. }
        ));
        write_json(&mut socket, &ClientMessage::Shutdown)?;
        assert!(matches!(
            serde_json::from_str::<ServerMessage>(socket.read()?.to_text()?)?,
            ServerMessage::Rejected { .. }
        ));
        drop(socket);
        let _ = server.join().unwrap();
        assert!(!stopped.load(Ordering::Acquire));
        let blockers = ["activeTerminals:2", "activeTurns:1", "pendingWrites:1"];
        for (action, confirmed) in [
            ("inspect", &[][..]),
            ("drain", &[][..]),
            ("drain", &blockers[1..]),
            ("drain", &blockers[..]),
            ("resume", &[][..]),
            ("shutdown", &[][..]),
        ] {
            let (mut socket, server) = open()?;
            write_json(
                &mut socket,
                &json!({ "maintenance": action, "token": owner, "confirmed": confirmed }),
            )?;
            let response: Vec<String> = serde_json::from_str(socket.read()?.to_text()?)?;
            server.join().unwrap()?;
            if action == "shutdown" {
                assert!(response.is_empty() && stopped.load(Ordering::Acquire));
            } else if action == "drain" && confirmed == blockers {
                assert!(response.is_empty());
                assert!(
                    dispatcher.transfer().is_err(),
                    "a new transfer raced shutdown"
                );
            } else if action == "resume" {
                assert!(response.is_empty());
                assert!(dispatcher.transfer().is_ok());
            } else {
                assert_eq!(response, blockers);
                assert!(
                    dispatcher.transfer().is_ok(),
                    "a changed blocker must leave the service open"
                );
                assert!(!stopped.load(Ordering::Acquire));
            }
        }
        Ok(())
    }

    #[test]
    fn maintenance_refuses_live_connections_then_excludes_new_work_until_resumed() {
        let hub = Arc::new(Hub::default());
        let dispatcher =
            RequestDispatcher::new(Arc::new(TestBackend::default()), hub.clone()).unwrap();
        let (messages, _rx) = test_outbox();
        let (id, _) = dispatcher.subscribe(&[], messages.clone(), false).unwrap();
        assert_eq!(
            dispatcher.maintenance("drain").unwrap(),
            ["connectedClient:1"]
        );
        drop(Subscription { id, hub: &hub });
        assert!(dispatcher.maintenance("drain").unwrap().is_empty());
        assert!(dispatcher.subscribe(&[], messages.clone(), true).is_err());
        let request = Request {
            request_id: Uuid::new_v4(),
            session_id: Uuid::nil(),
            runtime_id: Uuid::nil(),
            command: Command::GetSettings,
        };
        assert!(
            dispatcher
                .dispatch(request, messages.clone(), id, 1)
                .is_err()
        );
        dispatcher.maintenance("resume").unwrap();
        assert!(dispatcher.subscribe(&[], messages, true).is_ok());
    }

    #[test]
    fn stale_epoch_has_an_explicit_resync_even_when_the_journal_is_empty() {
        let hub = Hub::default();
        let (messages, _rx) = test_outbox();
        let id = Uuid::new_v4();
        let (_, replay) = hub.subscribe_with_recovery(
            &[ReplayCursor {
                session_id: id,
                runtime_id: Uuid::new_v4(),
                epoch: Uuid::new_v4(),
                sequence: 42,
            }],
            messages,
            true,
        );
        assert!(matches!(
            serde_json::from_str::<ServerMessage>(&replay[0].text).unwrap(),
            ServerMessage::ResyncRequired {session_ids} if session_ids==[id]
        ));
    }

    #[test]
    fn full_session_reserves_close_capacity_and_preserves_generation_order() {
        let session_id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        let (handled, received) = unbounded();
        let (release, release_start) = bounded(1);
        let hub = Arc::new(Hub::default());
        let dispatcher = RequestDispatcher::new(
            Arc::new(RuntimeOrderingBackend {
                blocked_session_id: session_id,
                handled,
                release_start,
            }),
            hub.clone(),
        )
        .unwrap();
        let (outgoing, responses) = test_outbox();
        let dispatch = |runtime_id, request_id, command| {
            dispatcher.dispatch(
                Request {
                    session_id,
                    runtime_id,
                    request_id,
                    command,
                },
                outgoing.clone(),
                0,
                128,
            )
        };
        dispatch(
            runtime_id,
            Uuid::new_v4(),
            Command::Start {
                options: test_start_options(),
            },
        )
        .unwrap();
        assert_eq!(
            received.recv_timeout(Duration::from_secs(2)).unwrap(),
            (session_id, "start")
        );
        for _ in 0..dispatch::MAX_SESSION_WAITING {
            dispatch(runtime_id, Uuid::nil(), Command::AttachSession).unwrap();
        }
        assert!(dispatch(runtime_id, Uuid::nil(), Command::AttachSession).is_err());
        let overflow = Uuid::new_v4();
        hub.cache_response(
            (overflow, None),
            &ResponseOutcome::Ok {
                payload: ResponsePayload::Ack,
            },
        );
        dispatch(runtime_id, overflow, Command::AttachSession).unwrap();
        assert!(matches!(responses.recv().unwrap(),
            ServerMessage::Response { request_id, outcome: ResponseOutcome::Error { .. } } if request_id == overflow));
        let stale = Uuid::new_v4();
        dispatch(Uuid::new_v4(), stale, Command::CloseSession).unwrap();
        release.send(()).unwrap();
        responses.recv().unwrap();
        assert!(matches!(responses.recv().unwrap(),
            ServerMessage::Response { request_id, outcome: ResponseOutcome::Ok { .. } } if request_id == stale));
        assert_eq!(
            hub.state.lock().active_runtimes.get(&session_id),
            Some(&runtime_id)
        );
        let close = Uuid::new_v4();
        dispatch(runtime_id, close, Command::CloseSession).unwrap();
        assert!(matches!(responses.recv().unwrap(),
            ServerMessage::Response { request_id, outcome: ResponseOutcome::Ok { .. } } if request_id == close));
        assert!(!hub.state.lock().active_runtimes.contains_key(&session_id));
    }

    #[test]
    fn runtime_commands_are_ordered_per_session_without_blocking_other_sessions() {
        let blocked_session_id = Uuid::new_v4();
        let blocked_runtime_id = Uuid::new_v4();
        let other_session_id = Uuid::new_v4();
        let other_runtime_id = Uuid::new_v4();
        let (handled, handled_rx) = unbounded();
        let (release_start, release_start_rx) = bounded(1);
        let dispatcher = RequestDispatcher::new(
            Arc::new(RuntimeOrderingBackend {
                blocked_session_id,
                handled,
                release_start: release_start_rx,
            }),
            Arc::new(Hub::default()),
        )
        .unwrap();
        let (start_outgoing, start_responses) = test_outbox();
        let (second_client_outgoing, second_client_responses) = test_outbox();
        let (other_outgoing, other_responses) = test_outbox();

        let blocked_start_id = Uuid::new_v4();
        dispatcher
            .dispatch(
                Request {
                    request_id: blocked_start_id,
                    session_id: blocked_session_id,
                    runtime_id: blocked_runtime_id,
                    command: Command::Start {
                        options: test_start_options(),
                    },
                },
                start_outgoing,
                0,
                1,
            )
            .unwrap();
        assert_eq!(
            handled_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            (blocked_session_id, "start")
        );

        let prompt_id = Uuid::new_v4();
        dispatcher
            .dispatch(
                Request {
                    request_id: prompt_id,
                    session_id: blocked_session_id,
                    runtime_id: blocked_runtime_id,
                    command: Command::Prompt {
                        context: None,
                        prompt: "after start".into(),
                        turn_id: None,
                        message_id: None,
                    },
                },
                second_client_outgoing,
                0,
                1,
            )
            .unwrap();

        let other_start_id = Uuid::new_v4();
        dispatcher
            .dispatch(
                Request {
                    request_id: other_start_id,
                    session_id: other_session_id,
                    runtime_id: other_runtime_id,
                    command: Command::Start {
                        options: test_start_options(),
                    },
                },
                other_outgoing.clone(),
                0,
                1,
            )
            .unwrap();
        assert_eq!(
            handled_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            (other_session_id, "start")
        );
        assert!(matches!(
            other_responses
                .recv_timeout(Duration::from_secs(1))
                .unwrap(),
            ServerMessage::Response { request_id, .. } if request_id == other_start_id
        ));
        assert!(handled_rx.recv_timeout(Duration::from_millis(50)).is_err());

        release_start.send(()).unwrap();
        assert!(matches!(
            start_responses
                .recv_timeout(Duration::from_secs(1))
                .unwrap(),
            ServerMessage::Response { request_id, .. } if request_id == blocked_start_id
        ));
        assert_eq!(
            handled_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            (blocked_session_id, "prompt")
        );
        assert!(matches!(
            second_client_responses
                .recv_timeout(Duration::from_secs(1))
                .unwrap(),
            ServerMessage::Response { request_id, .. } if request_id == prompt_id
        ));

        let blocked_close_id = Uuid::new_v4();
        dispatcher
            .dispatch(
                Request {
                    request_id: blocked_close_id,
                    session_id: blocked_session_id,
                    runtime_id: blocked_runtime_id,
                    command: Command::CloseSession,
                },
                other_outgoing.clone(),
                0,
                1,
            )
            .unwrap();
        let other_close_id = Uuid::new_v4();
        dispatcher
            .dispatch(
                Request {
                    request_id: other_close_id,
                    session_id: other_session_id,
                    runtime_id: other_runtime_id,
                    command: Command::CloseSession,
                },
                other_outgoing,
                0,
                1,
            )
            .unwrap();
        let mut close_responses = [false; 2];
        for _ in 0..2 {
            let ServerMessage::Response { request_id, .. } = other_responses
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
            else {
                panic!("expected a close response");
            };
            if request_id == blocked_close_id {
                close_responses[0] = true;
            } else if request_id == other_close_id {
                close_responses[1] = true;
            }
        }
        assert_eq!(close_responses, [true, true]);
    }

    fn test_start_options() -> WireDriverStartOptions {
        WireDriverStartOptions {
            provider: "codex".into(),
            binary: PathBuf::from("codex"),
            cwd: PathBuf::from("."),
            mode: "fullAccess".into(),
            model: None,
            reasoning_effort: None,
            service_tier: None,
            context_window: None,
            agent_preset: None,
            computer_use_enabled: false,
            provider_cursor: None,
        }
    }
}
