//! A PTY survives its view. Its process, viewer leases and byte cursor are
//! independent of the agent runtime and of the connection's chat replay log.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail, ensure};
use base64::Engine as _;
use launcher_diagnostics::Event;
use launcher_protocol::TerminalInfo;
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::server::TerminalPeer;
use crate::{Command, EventSink, ResponsePayload, WireDriverEvent};

use super::{DaemonTerminal, Output, PtyEvent};

const DETACHED_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_TERMINALS: usize = 64;
const HISTORY_BYTES: usize = 512 * 1024;
const HISTORY_CHUNKS: usize = 4096;
const REPLAY_BATCH: usize = 32 * 1024;

#[derive(Default)]
struct History {
    sequence: u64,
    bytes: usize,
    chunks: VecDeque<Box<[u8]>>,
    filter: super::replay::ReplayFilter,
}

impl History {
    fn push(&mut self, data: &[u8]) {
        self.sequence += 1;
        let filtered = self.filter.filter(data);
        self.bytes += filtered.len();
        self.chunks.push_back(filtered);
        while self.bytes > HISTORY_BYTES || self.chunks.len() > HISTORY_CHUNKS {
            self.bytes -= self.chunks.pop_front().unwrap().len();
        }
    }

    fn floor(&self) -> u64 {
        self.sequence - self.chunks.len() as u64
    }

    /// Replay may combine short reads. A cursor always denotes the final
    /// complete PTY read in the batch, including split UTF-8 or VT sequences.
    fn replay(&self, after: u64, mut send: impl FnMut(&[u8], u64, u64)) {
        let mut cursor = after.max(self.floor());
        let mut first = cursor + 1;
        let mut batch = Vec::new();
        for chunk in self.chunks.iter().skip((cursor - self.floor()) as usize) {
            if !batch.is_empty() && batch.len() + chunk.len() > REPLAY_BATCH {
                send(&batch, first, cursor);
                first = cursor + 1;
                batch.clear();
            }
            batch.extend_from_slice(chunk);
            cursor += 1;
        }
        if first <= cursor {
            send(&batch, first, cursor);
        }
    }
}

struct Stream {
    info: TerminalInfo,
    legacy: bool,
    viewers: HashMap<u64, TerminalPeer>,
    writer: Option<u64>,
    detached: Option<Instant>,
    exited: Option<(Instant, Option<u32>)>,
    history: History,
    // Unlike the output cursor, this also advances for directed controls.
    wire_sequence: u64,
}

fn output(data: &[u8], first: u64, sequence: u64, replay: bool) -> WireDriverEvent {
    let data = base64::engine::general_purpose::STANDARD.encode(data);
    WireDriverEvent::new(
        "terminalOutput",
        json!({ "data": data, "firstSequence": first, "sequence": sequence, "replay": replay }),
    )
}

/// Replace an overflowing frame with a single control message on this
/// connection. The client can reattach from the last consumed cursor.
fn deliver(
    peer: &TerminalPeer,
    frame: tungstenite::Utf8Bytes,
    info: &TerminalInfo,
    seq: u64,
    limited: bool,
) -> bool {
    if !limited {
        return peer.enqueue(frame);
    }
    if peer.enqueue_output(frame) {
        return true;
    }
    if peer.connected() {
        Event::scoped("terminal.lagged", info.terminal_id, info.runtime_id).warn();
        peer.enqueue(peer.encode(
            info.terminal_id,
            info.runtime_id,
            seq,
            WireDriverEvent::new("terminalLagged", Value::Null),
        ));
    }
    false
}

impl Stream {
    fn prune(&mut self, now: Instant) {
        self.viewers.retain(|_, peer| peer.connected());
        self.writer = self.writer.filter(|id| self.viewers.contains_key(id));
        self.info.has_writer = self.writer.is_some() && !self.info.exited;
        if self.viewers.is_empty() {
            self.detached.get_or_insert(now);
        } else {
            self.detached = None;
        }
    }

    fn expired(&self, now: Instant) -> bool {
        // The exit record gets its own retention window, even if the shell
        // finished near the end of a detached lease or was kept alive.
        if let Some((at, _)) = self.exited {
            return self.legacy || now.saturating_duration_since(at) >= DETACHED_TTL;
        }
        !self.info.keep_alive
            && self
                .detached
                .is_some_and(|at| self.legacy || now.saturating_duration_since(at) >= DETACHED_TTL)
    }

    fn broadcast(&mut self, event: WireDriverEvent) {
        let Some(first) = self.viewers.values().next() else {
            return;
        };
        self.wire_sequence += 1;
        let limited = !self.legacy && event.kind == "terminalOutput";
        let frame = first.encode(
            self.info.terminal_id,
            self.info.runtime_id,
            self.wire_sequence,
            event,
        );
        let before = self.viewers.len();
        self.viewers.retain(|_, target| {
            deliver(
                target,
                frame.clone(),
                &self.info,
                self.wire_sequence,
                limited,
            )
        });
        if self.viewers.len() != before {
            self.prune(Instant::now());
        }
    }

    fn state(&self, viewer: u64) -> Value {
        json!({
            "writable": self.writer == Some(viewer) && !self.info.exited,
            "cols": self.info.cols, "rows": self.info.rows,
            "keepAlive": self.info.keep_alive,
        })
    }

    fn controls(&mut self, skip: Option<u64>) {
        if self.legacy {
            return;
        }
        for (&id, target) in &self.viewers {
            if Some(id) != skip {
                self.wire_sequence += 1;
                target.enqueue(target.encode(
                    self.info.terminal_id,
                    self.info.runtime_id,
                    self.wire_sequence,
                    WireDriverEvent::new("terminalControl", self.state(id)),
                ));
            }
        }
    }

    /// The reader shares this lock. No live output can overtake the initial
    /// replay or be lost between the history snapshot and viewer registration.
    fn attach(
        &mut self,
        peer: TerminalPeer,
        after: u64,
        takeover: bool,
        claim: bool,
    ) -> anyhow::Result<()> {
        self.prune(Instant::now());
        ensure!(peer.connected(), "terminal connection is closed");
        let id = peer.id;
        let previous = self.writer;
        if takeover || (claim && previous.is_none()) {
            self.writer = Some(id);
        }
        self.info.has_writer = self.writer.is_some() && !self.info.exited;
        self.detached = None;
        let mut delivered = true;
        if !self.legacy {
            let gap = after < self.history.floor() || after > self.history.sequence;
            if gap {
                let mut event = self.diagnostic("terminal.replay_gap");
                event.cause = Some(if after > self.history.sequence {
                    "ahead"
                } else {
                    "expired"
                });
                event.warn();
            }
            let mut state = self.state(id);
            state["gap"] = gap.into();
            let mut send = |event: WireDriverEvent| {
                if !delivered {
                    return;
                }
                let limited = event.kind == "terminalOutput";
                self.wire_sequence += 1;
                let frame = peer.encode(
                    self.info.terminal_id,
                    self.info.runtime_id,
                    self.wire_sequence,
                    event,
                );
                delivered = deliver(&peer, frame, &self.info, self.wire_sequence, limited);
            };
            send(WireDriverEvent::new("terminalAttached", state));
            self.history
                .replay(if gap { 0 } else { after }, |bytes, first, seq| {
                    send(output(bytes, first, seq, true))
                });
            send(WireDriverEvent::new(
                "terminalReady",
                json!({ "sequence": self.history.sequence }),
            ));
            if let Some((_, exit_code)) = self.exited {
                send(WireDriverEvent::new(
                    "terminalExited",
                    json!({ "closed": false, "exitCode": exit_code }),
                ));
            }
        }
        if delivered {
            self.viewers.insert(id, peer);
        } else {
            self.viewers.remove(&id);
            self.prune(Instant::now());
        }
        if self.writer != previous {
            self.controls(Some(id));
        }
        Ok(())
    }

    fn resize(&mut self, pty: &DaemonTerminal, cols: u16, rows: u16) -> anyhow::Result<()> {
        let size = (cols.max(2), rows.max(1));
        if (self.info.cols, self.info.rows) != size {
            pty.resize(size.0, size.1)?;
            (self.info.cols, self.info.rows) = size;
            self.controls(None);
        }
        Ok(())
    }

    fn receive(&mut self, event: PtyEvent<'_>) {
        if self.info.exited {
            return;
        }
        match event {
            PtyEvent::Output(data) => {
                if !self.legacy {
                    self.history.push(data);
                }
                if !self.viewers.is_empty() {
                    let seq = self.history.sequence;
                    self.broadcast(output(data, seq, seq, false));
                }
            }
            PtyEvent::Exited(exit_code) => {
                let mut event = self.diagnostic("terminal.exited");
                event.exit_code = exit_code.and_then(|code| i32::try_from(code).ok());
                event.emit();
                self.finish(exit_code);
            }
            PtyEvent::Error(error) => {
                let mut event = self.diagnostic("terminal.read_failed");
                event.classify_only(&error);
                event.error();
                self.broadcast(WireDriverEvent::new("terminalError", error.into()));
                self.finish(None);
            }
        }
    }

    fn diagnostic(&self, name: &'static str) -> Event {
        Event::scoped(name, self.info.terminal_id, self.info.runtime_id)
    }

    fn finish(&mut self, exit_code: Option<u32>) {
        self.exited = Some((Instant::now(), exit_code));
        self.info.exited = true;
        self.info.has_writer = false;
        self.info.keep_alive = false;
        self.broadcast(WireDriverEvent::new(
            "terminalExited",
            json!({ "closed": false, "exitCode": exit_code }),
        ));
    }
}

struct Entry {
    stream: Arc<Mutex<Stream>>,
    // The reader owns only Stream. Only an RPC or the reaper can drop the
    // process and join the reader, never the reader itself.
    process: Option<Arc<DaemonTerminal>>,
}

type Entries = Mutex<HashMap<Uuid, Entry>>;

pub(crate) struct Registry {
    entries: Arc<Entries>,
    // A command or the reaper can own the last PTY reference outside
    // entries. Shutdown waits for those owners after signalling every PTY.
    active_operations: Arc<RwLock<()>>,
    shutting_down: AtomicBool,
    wake: SyncSender<()>,
}

impl Registry {
    pub fn new() -> anyhow::Result<Self> {
        let entries = Arc::new(Entries::default());
        let weak = Arc::downgrade(&entries);
        let active_operations = Arc::new(RwLock::new(()));
        let operations = active_operations.clone();
        let (wake, receiver) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("launcher-terminal-reaper".into())
            .spawn(move || {
                // Sleep indefinitely on an empty registry. An exit wakes us
                // immediately, so a finished shell doesn't wait for a user RPC.
                let mut idle = true;
                loop {
                    if idle {
                        if receiver.recv().is_err() {
                            break;
                        }
                    } else if let Err(mpsc::RecvTimeoutError::Disconnected) =
                        receiver.recv_timeout(Duration::from_secs(1))
                    {
                        break;
                    }
                    let Some(entries) = weak.upgrade() else {
                        break;
                    };
                    let _active = operations.read();
                    idle = Self::reap(&entries, Instant::now());
                }
            })
            .context("start terminal reaper")?;
        Ok(Self {
            entries,
            active_operations,
            shutting_down: AtomicBool::new(false),
            wake,
        })
    }

    fn reap(entries: &Entries, now: Instant) -> bool {
        let mut stopped = Vec::new();
        let mut entries = entries.lock();
        entries.retain(|_, entry| {
            let mut stream = entry.stream.lock();
            stream.prune(now);
            let expired = stream.expired(now);
            if (expired || stream.info.exited)
                && let Some(process) = entry.process.take()
            {
                if !stream.info.exited {
                    stream.diagnostic("terminal.lease_expired").emit();
                }
                stopped.push(process);
            }
            !expired
        });
        let idle = entries.is_empty();
        drop(entries);
        for process in &stopped {
            process.begin_shutdown();
        }
        drop(stopped);
        idle
    }

    pub fn active(&self) -> usize {
        self.entries
            .lock()
            .values()
            .filter(|entry| !entry.stream.lock().info.exited)
            .count()
    }

    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        let entries = std::mem::take(&mut *self.entries.lock());
        for process in entries.values().filter_map(|entry| entry.process.as_ref()) {
            process.begin_shutdown();
        }
        // No registry or stream lock may be held here. Active writes now
        // observe the stop flag, release their references and finish promptly.
        let _exclusive = self.active_operations.write();
        drop(entries);
    }

    fn list(&self, cwd: &Path) -> ResponsePayload {
        let mut terminals = Vec::new();
        let now = Instant::now();
        for entry in self.entries.lock().values() {
            let mut stream = entry.stream.lock();
            if !stream.legacy && stream.info.cwd == cwd {
                stream.prune(now);
                if !stream.expired(now) {
                    terminals.push(stream.info.clone());
                }
            }
        }
        terminals.sort_by_key(|info| (info.exited, info.terminal_id));
        ResponsePayload::TerminalList { terminals }
    }

    // Caller serializes all commands by terminal id. Process startup and
    // teardown never hold the registry lock or another terminal's stream lock.
    pub fn handle(
        &self,
        terminal_id: Uuid,
        runtime_id: Uuid,
        notification: bool,
        command: Command,
        events: EventSink,
        open: impl FnOnce(&Path, u16, u16, Output) -> anyhow::Result<DaemonTerminal>,
    ) -> anyhow::Result<ResponsePayload> {
        if let Command::ListTerminals { cwd } = command {
            return Ok(self.list(&cwd));
        }
        let _active = self.active_operations.read();
        let peer = events.terminal_peer()?;
        let now = Instant::now();
        let mut entries = self.entries.lock();
        ensure!(
            !self.shutting_down.load(Ordering::Acquire),
            "daemon is shutting down"
        );
        let legacy = matches!(command, Command::OpenTerminal { .. });
        if let Command::CreateTerminal {
            ref cwd,
            cols,
            rows,
        }
        | Command::OpenTerminal {
            ref cwd,
            cols,
            rows,
        } = command
        {
            ensure!(
                !terminal_id.is_nil() && !runtime_id.is_nil(),
                "missing terminal identity"
            );
            ensure!(
                legacy || terminal_id != runtime_id,
                "a terminal requires a separate runtime id"
            );
            if let Some(entry) = entries.get(&terminal_id) {
                let stream = entry.stream.clone();
                let mut stream = stream.lock();
                stream.prune(now);
                ensure!(
                    stream.legacy == legacy
                        && stream.info.runtime_id == runtime_id
                        && stream.info.cwd == *cwd,
                    "terminal id already in use"
                );
                if !legacy {
                    ensure!(!stream.expired(now), "terminal is closed or expired");
                    drop(entries);
                    stream.attach(peer, 0, false, true)?;
                    return Ok(ResponsePayload::Ack);
                }
                ensure!(
                    stream.writer.is_none_or(|writer| writer == peer.id),
                    "terminal belongs to another connection"
                );
                stream.viewers.clear();
            }
            let mut previous = entries.remove(&terminal_id);
            if entries.len() >= MAX_TERMINALS {
                // Only completed records are expendable. Never sacrifice a
                // live job (including a pinned, detached one) for a new tab.
                let oldest = entries
                    .iter()
                    .filter_map(|(&id, entry)| entry.stream.lock().exited.map(|(at, _)| (at, id)))
                    .min();
                let (_, id) = oldest.context("too many open terminals")?;
                previous = entries.remove(&id);
            }
            drop(entries);
            drop(previous);
            self.start(
                TerminalInfo {
                    terminal_id,
                    runtime_id,
                    cwd: cwd.clone(),
                    cols: cols.max(2),
                    rows: rows.max(1),
                    has_writer: false,
                    keep_alive: false,
                    exited: false,
                },
                legacy,
                peer,
                open,
            )?;
            return Ok(ResponsePayload::Ack);
        }
        let Some(entry) = entries.get(&terminal_id) else {
            if matches!(command, Command::CloseTerminal | Command::DetachTerminal) {
                return Ok(ResponsePayload::Ack);
            }
            bail!("terminal is closed or expired")
        };
        let shared = entry.stream.clone();
        let mut stream = shared.lock();
        stream.prune(now);
        ensure!(
            stream.info.runtime_id == runtime_id,
            "terminal runtime has changed"
        );
        ensure!(!stream.expired(now), "terminal is closed or expired");
        match command {
            Command::AttachTerminal {
                after_sequence,
                take_control,
                claim_if_free,
            } => {
                ensure!(!stream.legacy, "legacy terminals cannot be attached");
                drop(entries);
                stream.attach(peer, after_sequence, take_control, claim_if_free)?;
            }
            Command::DetachTerminal => {
                stream.viewers.remove(&peer.id);
                stream.prune(now);
            }
            _ => {
                ensure!(
                    stream.writer == Some(peer.id),
                    "terminal input is controlled by another connection"
                );
                match command {
                    Command::CloseTerminal => {
                        stream.info.exited = true;
                        stream.broadcast(WireDriverEvent::new(
                            "terminalExited",
                            json!({ "closed": true }),
                        ));
                        let removed = entries.remove(&terminal_id);
                        drop(entries);
                        drop(stream);
                        drop(removed);
                    }
                    Command::SetTerminalKeepAlive { keep_alive } => {
                        ensure!(
                            !stream.legacy && !stream.info.exited,
                            "terminal is not running"
                        );
                        if stream.info.keep_alive != keep_alive {
                            stream.info.keep_alive = keep_alive;
                            stream.controls(None);
                        }
                    }
                    Command::WriteTerminal { data } => {
                        let pty = entry
                            .process
                            .clone()
                            .filter(|_| !stream.info.exited)
                            .context("terminal is not running")?;
                        drop(entries);
                        drop(stream);
                        if let Err(error) = pty.write(data) {
                            // Notification senders may already have queued a
                            // suffix or Enter. Detach this peer before another
                            // command runs. The directed terminalError lets it
                            // explicitly reattach and inspect the partial line.
                            if notification {
                                let mut stream = shared.lock();
                                stream.viewers.remove(&peer.id);
                                stream.prune(Instant::now());
                            }
                            return Err(error);
                        }
                    }
                    Command::ResizeTerminal { cols, rows } => {
                        let pty = entry
                            .process
                            .clone()
                            .filter(|_| !stream.info.exited)
                            .context("terminal is not running")?;
                        drop(entries);
                        let result = stream.resize(&pty, cols, rows);
                        // Shutdown may have removed the registry's reference.
                        // Release the stream before the last PTY joins its reader,
                        // including when the resize failed.
                        drop(stream);
                        result?;
                    }
                    _ => bail!("unexpected terminal command"),
                }
            }
        }
        Ok(ResponsePayload::Ack)
    }

    fn start(
        &self,
        info: TerminalInfo,
        legacy: bool,
        peer: TerminalPeer,
        open: impl FnOnce(&Path, u16, u16, Output) -> anyhow::Result<DaemonTerminal>,
    ) -> anyhow::Result<()> {
        let stream = Arc::new(Mutex::new(Stream {
            info: info.clone(),
            legacy,
            viewers: HashMap::new(),
            writer: None,
            detached: None,
            exited: None,
            history: History::default(),
            wire_sequence: 0,
        }));
        let output = stream.clone();
        let wake = self.wake.clone();
        let mut state = stream.lock();
        let process = open(
            &info.cwd,
            info.cols,
            info.rows,
            Box::new(move |event| {
                let finished = !matches!(event, PtyEvent::Output(_));
                output.lock().receive(event);
                if finished {
                    let _ = wake.try_send(());
                }
            }),
        )?;
        let mut entries = self.entries.lock();
        let shutting_down = self.shutting_down.load(Ordering::Acquire);
        if shutting_down || entries.len() >= MAX_TERMINALS {
            // Release the unpublished stream before dropping the PTY. The
            // reader may already be waiting to deliver the shell's prompt.
            drop(entries);
            drop(state);
            if shutting_down {
                bail!("daemon is shutting down");
            }
            bail!("too many open terminals");
        }
        // The creating connection may have gone away during shell startup.
        // Such a shell is still discoverable and subject to the normal TTL.
        if state.attach(peer, 0, false, true).is_err() {
            state.diagnostic("terminal.initial_attach_failed").warn();
            state.detached = Some(Instant::now());
        }
        drop(state);
        entries.insert(
            info.terminal_id,
            Entry {
                stream,
                process: Some(Arc::new(process)),
            },
        );
        drop(entries);
        let _ = self.wake.try_send(());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_replay_bounds_both_bytes_and_chunk_count_and_batches_complete_reads() {
        let mut history = History::default();
        for _ in 0..HISTORY_CHUNKS + 3 {
            history.push(&[0xff]);
        }
        assert_eq!(history.floor(), 3);
        let mut replay = Vec::new();
        history.replay(0, |bytes, first, last| {
            replay.push((bytes.len(), first, last))
        });
        assert_eq!(replay, [(HISTORY_CHUNKS, 4, history.sequence)]);
        for _ in 0..HISTORY_BYTES / REPLAY_BATCH {
            history.push(&[0; REPLAY_BATCH]);
        }
        assert_eq!(history.bytes, HISTORY_BYTES);
        assert_eq!(history.floor(), HISTORY_CHUNKS as u64 + 3);
        history.replay(history.sequence, |_, _, _| panic!("duplicate output"));
        let mut tail = Vec::new();
        history.push(&[0xe4, 0xb8]);
        history.push(&[0xad, 0x1b]);
        history.push(b"[0m");
        history.replay(history.sequence - 3, |bytes, first, last| {
            assert_eq!((first, last), (history.sequence - 2, history.sequence));
            tail.extend_from_slice(bytes);
        });
        assert_eq!(tail, "中\x1b[0m".as_bytes());
    }

    #[test]
    fn terminal_retention_expires_detached_shells_but_not_pinned_or_attached_ones() {
        let now = Instant::now();
        let mut stream = Stream {
            info: TerminalInfo {
                terminal_id: Uuid::new_v4(),
                runtime_id: Uuid::new_v4(),
                cwd: "/".into(),
                cols: 80,
                rows: 24,
                has_writer: false,
                keep_alive: false,
                exited: false,
            },
            legacy: false,
            viewers: HashMap::new(),
            writer: None,
            detached: None,
            exited: None,
            history: History::default(),
            wire_sequence: 0,
        };
        assert!(!stream.expired(now + DETACHED_TTL));
        stream.prune(now);
        assert!(!stream.expired(now + DETACHED_TTL - Duration::from_secs(1)));
        assert!(stream.expired(now + DETACHED_TTL));
        stream.info.keep_alive = true;
        assert!(!stream.expired(now + DETACHED_TTL));
        stream.receive(PtyEvent::Exited(Some(0)));
        stream.exited = Some((now + DETACHED_TTL, Some(0)));
        assert!(stream.info.exited && !stream.info.keep_alive);
        assert!(!stream.expired(now + DETACHED_TTL + Duration::from_secs(1)));
        assert!(stream.expired(now + 2 * DETACHED_TTL));
    }
}
