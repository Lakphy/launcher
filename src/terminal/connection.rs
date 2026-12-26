//! One serial consumer per surface. The daemon owns the child, and only the
//! output sequence actually handed to this emulator can be used for resume.
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::TerminalTarget;
use anyhow::{Result, anyhow, bail, ensure};
use base64::Engine as _;
use crossbeam_channel::{Receiver, Sender, bounded, never, select};
use futures::channel::mpsc::UnboundedSender;
use launcher_client::{Command, DaemonClient, WireDriverEvent};
use uuid::Uuid;

#[cfg(launcher_ghostty)]
use super::ghostty::{GhosttyHost as TerminalHost, GhosttyWriter as TerminalWriter};
#[cfg(not(launcher_ghostty))]
use super::{TerminalSession as TerminalHost, TerminalWriter};

/// Even generations accept input. Pausing retires every outstanding byte,
/// including callbacks that are still waiting on the GPUI event queue.
#[derive(Default)]
pub(super) struct InputGate(AtomicUsize);

impl InputGate {
    pub(super) fn generation(&self) -> Option<usize> {
        let value = self.0.load(Ordering::Acquire);
        (value & 1 == 0).then_some(value)
    }

    // Retire callbacks queued on the UI thread without changing pause state.
    fn retire(&self) {
        self.0.fetch_add(2, Ordering::AcqRel);
    }

    pub(super) fn pause(&self) {
        self.0.fetch_or(1, Ordering::AcqRel);
    }

    pub(super) fn resume(&self) {
        let _ = self
            .0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                (value & 1 != 0).then_some(value.wrapping_add(1))
            });
    }
}

const MAX_ACTIONS: usize = 512;
const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
const WRITE_CHUNK: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Status {
    Connecting,
    Connected {
        writable: bool,
        keep_alive: bool,
        managed: bool,
    },
    Reconnecting,
    Failed,
    Exited(Option<u32>),
}

pub(super) enum Update {
    Source(DaemonClient),
    #[cfg(not(launcher_ghostty))]
    Grid,
    State(Status),
    Gap,
    InputInterrupted(Option<String>),
    Failed(String),
}

pub(super) enum Action {
    Input(Vec<u8>, usize),
    Resize(u16, u16),
    TakeControl,
    KeepAlive(bool),
    Terminate,
}

pub(super) struct Connection {
    input_gate: Arc<InputGate>,
    actions: Sender<Action>,
    queued_bytes: Arc<AtomicUsize>,
    _stop: Sender<()>,
}

impl Connection {
    pub fn start(
        target: TerminalTarget,
        cwd: PathBuf,
        size: (u16, u16),
        host: &TerminalHost,
        updates: UnboundedSender<Update>,
    ) -> Result<Self> {
        let writer = host.writer();
        let input_gate = host.input_gate().clone();
        let worker_gate = input_gate.clone();
        let (actions, input) = bounded(MAX_ACTIONS);
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let input_bytes = queued_bytes.clone();
        let (stop, shutdown) = bounded(1);
        std::thread::Builder::new()
            .name("launcher-terminal".into())
            .spawn(move || {
                let TerminalTarget { id, daemon, source } = target;
                let clients = daemon.subscribe_clients();
                drop(daemon);
                let mut stream = Stream {
                    terminal: id.terminal,
                    runtime: id.runtime,
                    cwd,
                    size,
                    writer,
                    input_gate: worker_gate,
                    input,
                    input_bytes,
                    buffered: VecDeque::new(),
                    writing: false,
                    shutdown,
                    updates,
                    cursor: 0,
                    writable: true,
                    keep_alive: false,
                    pending_bytes: 0,
                    ready: false,
                    after_gap: false,
                };
                if let Err(error) = stream.run(clients, source) {
                    stream.publish(Update::Failed(error.to_string()));
                }
            })?;
        Ok(Self {
            input_gate,
            actions,
            queued_bytes,
            _stop: stop,
        })
    }

    pub fn send(&self, action: Action) -> bool {
        let Action::Input(data, generation) = &action else {
            return self.actions.try_send(action).is_ok();
        };
        if self.input_gate.generation() != Some(*generation) {
            return false;
        }
        let len = data.len();
        // Reject a full paste before enqueueing any of it. Never block GPUI.
        if self
            .queued_bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(len)
                    .filter(|total| *total <= MAX_INPUT_BYTES)
            })
            .is_err()
        {
            self.input_gate.pause();
            return false;
        }
        if self.actions.try_send(action).is_err() {
            self.input_gate.pause();
            self.queued_bytes.fetch_sub(len, Ordering::Relaxed);
            return false;
        }
        true
    }
}

// Batch keystrokes accumulated during one network round trip, and collapse
// adjacent resizes without moving them across any input or control.
fn buffer(actions: &mut VecDeque<Action>, action: Action) {
    match (actions.back_mut(), action) {
        (Some(Action::Input(previous, old)), Action::Input(data, generation))
            if *old == generation && previous.len() + data.len() <= WRITE_CHUNK =>
        {
            previous.extend(data)
        }
        (_, Action::Input(data, generation)) if data.len() > WRITE_CHUNK => {
            actions.extend(
                data.chunks(WRITE_CHUNK)
                    .map(|part| Action::Input(part.to_vec(), generation)),
            );
        }
        (Some(previous @ Action::Resize(..)), next @ Action::Resize(..)) => *previous = next,
        (_, action) => actions.push_back(action),
    }
}

struct Stream {
    terminal: Uuid,
    runtime: Uuid,
    cwd: PathBuf,
    size: (u16, u16),
    writer: TerminalWriter,
    input_gate: Arc<InputGate>,
    input: Receiver<Action>,
    input_bytes: Arc<AtomicUsize>,
    buffered: VecDeque<Action>,
    writing: bool,
    shutdown: Receiver<()>,
    updates: UnboundedSender<Update>,
    cursor: u64,
    writable: bool,
    keep_alive: bool,
    pending_bytes: usize,
    ready: bool,
    after_gap: bool,
}

enum End {
    Disconnect,
    Closed,
    Exited(Option<u32>),
}

impl Stream {
    fn publish(&self, update: Update) {
        let _ = self.updates.unbounded_send(update);
    }

    fn discard_input(&mut self, failure: Option<String>) {
        let mut interrupted = std::mem::take(&mut self.writing);
        for action in std::mem::take(&mut self.buffered)
            .into_iter()
            .chain(self.input.try_iter().take(MAX_ACTIONS))
        {
            match action {
                Action::Input(data, _) => {
                    interrupted = true;
                    self.input_bytes.fetch_sub(data.len(), Ordering::Relaxed);
                }
                // An input error alone doesn't invalidate other controls
                // (particularly a confirmed request to terminate the shell).
                _ if failure.is_some() => buffer(&mut self.buffered, action),
                Action::Resize(cols, rows) => self.size = (cols, rows),
                _ => {}
            }
        }
        if interrupted || failure.is_some() {
            self.input_gate.pause();
            self.publish(Update::InputInterrupted(failure));
        }
    }

    fn run(
        &mut self,
        clients: Receiver<DaemonClient>,
        mut source: Option<DaemonClient>,
    ) -> Result<()> {
        let mut create = source.is_none();
        let mut epoch = None;
        loop {
            let client = crossbeam_channel::select_biased! {
                recv(self.shutdown) -> _ => return Ok(()),
                recv(clients) -> client => client?,
            };
            if client.is_disconnected() {
                continue;
            }
            let info = client.daemon_info();
            if source
                .take()
                .is_some_and(|expected| !expected.same_connection(&client))
                || (epoch.is_some() && info.epoch != epoch)
            {
                self.publish(Update::State(Status::Exited(None)));
                return Ok(());
            }
            epoch = info.epoch;
            self.publish(Update::Source(client.clone()));
            let managed = info.capabilities.iter().any(|c| c == "terminalV2");
            ensure!(
                managed || !info.capabilities.iter().any(|c| c == "hostWorkspace"),
                "This daemon does not support terminals"
            );
            ensure!(
                managed || create,
                "This daemon cannot reconnect to a terminal"
            );
            loop {
                // New transport or overflow: never replay keystrokes queued
                // while the previous subscription was going away.
                self.input_gate.retire();
                self.discard_input(None);
                let route = client.subscribe_terminal(self.terminal, self.runtime)?;
                let command = if create {
                    let cwd = self.cwd.clone();
                    let (cols, rows) = self.size;
                    if managed {
                        Command::CreateTerminal { cwd, cols, rows }
                    } else {
                        Command::OpenTerminal { cwd, cols, rows }
                    }
                } else {
                    self.attach_command(false)
                };
                // If the response is lost, the shell might already exist.
                // Only an attach is safe on the next connection.
                create = false;
                let outcome = client
                    .request(self.terminal, self.runtime, command)
                    .and_then(|_| self.consume(&client, route.events(), managed));
                self.writer.set_read_only(true);
                match outcome {
                    Ok(End::Closed) => return Ok(()),
                    Ok(End::Exited(code)) => {
                        if managed {
                            let _ =
                                client.notify(self.terminal, self.runtime, Command::DetachTerminal);
                        } else {
                            let _ =
                                client.notify(self.terminal, self.runtime, Command::CloseTerminal);
                        }
                        self.publish(Update::State(Status::Exited(code)));
                        return Ok(());
                    }
                    Err(error) if !client.is_disconnected() => {
                        if managed {
                            let _ =
                                client.notify(self.terminal, self.runtime, Command::DetachTerminal);
                        }
                        return Err(error);
                    }
                    _ => {}
                }
                self.ready = false;
                self.discard_input(None);
                self.publish(Update::State(Status::Reconnecting));
                ensure!(
                    managed,
                    "Terminal disconnected. This daemon cannot resume a shell."
                );
                if client.is_disconnected() {
                    break;
                }
                // Only this receiver overflowed. Catch up on the same socket.
            }
        }
    }

    fn attach_command(&self, take_control: bool) -> Command {
        Command::AttachTerminal {
            after_sequence: self.cursor,
            claim_if_free: self.writable,
            take_control,
        }
    }

    fn consume(
        &mut self,
        client: &DaemonClient,
        events: &Receiver<launcher_client::SequencedEvent>,
        managed: bool,
    ) -> Result<End> {
        let mut awaiting_attachment = managed;
        let (completed, replies) = bounded::<Result<()>>(1);
        let blocked = never();
        if !managed {
            self.writable = true;
            self.ready = true;
            self.connected(false);
        }
        loop {
            let input = if self.writing { &blocked } else { &self.input };
            select! {
                recv(self.shutdown) -> _ => {
                    let command = if managed { Command::DetachTerminal } else { Command::CloseTerminal };
                    let _ = client.notify(self.terminal, self.runtime, command);
                    return Ok(End::Closed);
                }
                recv(input) -> action => {
                    let Ok(action) = action else {
                        // The shutdown sender is dropped with the action sender.
                        continue;
                    };
                    buffer(&mut self.buffered, action);
                    for action in self.input.try_iter().take(MAX_ACTIONS - 1) {
                        buffer(&mut self.buffered, action);
                    }
                }
                recv(replies) -> reply => {
                    if let Err(error) = reply? {
                        // A prefix may have reached the shell. Drop the queued
                        // suffix (especially Enter) and never retry a write.
                        self.discard_input(Some(error.to_string()));
                        if client.is_disconnected() { return Ok(End::Disconnect); }
                    }
                    self.writing = false;
                }
                recv(events) -> event => {
                    let Ok(event) = event else { return Ok(End::Disconnect); };
                    match event.event.kind.as_str() {
                        "terminalLagged" if managed => return Ok(End::Disconnect),
                        "terminalAttached" => awaiting_attachment = false,
                        "terminalExited" | "terminalError" => {}
                        _ if awaiting_attachment => continue,
                        _ => {}
                    }
                    if let Some(end) = self.event(client, event.event, managed)? { return Ok(end); }
                }
            }
            while !self.writing
                && let Some(action) = self.buffered.pop_front()
            {
                match action {
                    Action::Resize(cols, rows) => {
                        if self.size == (cols, rows) {
                            continue;
                        }
                        self.size = (cols, rows);
                        if self.ready && self.writable {
                            self.resize(client)?;
                        }
                    }
                    Action::Input(data, generation) => {
                        self.input_bytes.fetch_sub(data.len(), Ordering::Relaxed);
                        if self.input_gate.generation() != Some(generation) {
                            continue;
                        }
                        if !self.ready || !self.writable {
                            self.input_gate.pause();
                            self.publish(Update::InputInterrupted(None));
                            continue;
                        }
                        // Keep draining PTY output while waiting for the
                        // write ACK. Only one input command is outstanding.
                        self.writing = true;
                        let reply = client.request_control(
                            self.terminal,
                            self.runtime,
                            Command::WriteTerminal { data },
                        );
                        let completed = completed.clone();
                        smol::spawn(async move {
                            let result = match reply {
                                Ok(reply) => reply.await,
                                Err(error) => Err(error),
                            };
                            let _ = completed.try_send(result);
                        })
                        .detach();
                    }
                    Action::TakeControl if self.ready && managed && !self.writable => {
                        self.ready = false;
                        awaiting_attachment = true;
                        client.request(self.terminal, self.runtime, self.attach_command(true))?;
                    }
                    Action::Terminate if self.ready && self.writable => {
                        client.request(self.terminal, self.runtime, Command::CloseTerminal)?;
                    }
                    Action::KeepAlive(keep_alive) if self.ready && managed && self.writable => {
                        client.request(
                            self.terminal,
                            self.runtime,
                            Command::SetTerminalKeepAlive { keep_alive },
                        )?;
                    }
                    _ => {}
                }
            }
        }
    }

    fn connected(&self, managed: bool) {
        self.writer.set_read_only(!self.writable);
        self.publish(Update::State(Status::Connected {
            writable: self.writable,
            keep_alive: self.keep_alive,
            managed,
        }));
    }

    fn resize(&self, client: &DaemonClient) -> Result<()> {
        let (cols, rows) = self.size;
        client.notify(
            self.terminal,
            self.runtime,
            Command::ResizeTerminal { cols, rows },
        )
    }

    fn event(
        &mut self,
        client: &DaemonClient,
        event: WireDriverEvent,
        managed: bool,
    ) -> Result<Option<End>> {
        let data = event.payload;
        match event.kind.as_str() {
            "terminalAttached" | "terminalControl" => {
                let was_writer = self.writable;
                self.writable = data["writable"].as_bool().unwrap_or(false);
                self.keep_alive = data["keepAlive"].as_bool().unwrap_or(false);
                if event.kind == "terminalAttached" {
                    self.ready = false;
                    self.writer.set_read_only(true);
                    self.after_gap = data["gap"].as_bool() == Some(true);
                    if self.after_gap {
                        self.cursor = 0;
                        self.writer.reset();
                        self.publish(Update::Gap);
                    }
                } else if self.ready {
                    if self.writable && !was_writer {
                        self.resize(client)?;
                    }
                    self.connected(managed);
                }
            }
            "terminalReady" => {
                self.writer.drain();
                self.pending_bytes = 0;
                let sequence = data["sequence"]
                    .as_u64()
                    .ok_or_else(|| anyhow!("Missing terminal cursor"))?;
                ensure!(
                    self.after_gap || sequence == self.cursor,
                    "Incomplete terminal replay"
                );
                self.cursor = sequence;
                self.after_gap = false;
                self.ready = true;
                if self.writable {
                    self.resize(client)?;
                }
                self.connected(managed);
            }
            "terminalOutput" => {
                let sequence = data["sequence"].as_u64();
                if managed {
                    let next = sequence.ok_or_else(|| anyhow!("Missing terminal sequence"))?;
                    if next <= self.cursor {
                        return Ok(None);
                    }
                    let first = data["firstSequence"].as_u64().unwrap_or(next);
                    ensure!(
                        first > 0
                            && first <= next
                            && (self.after_gap || first == self.cursor + 1)
                            && data["replay"].as_bool() == Some(!self.ready)
                            && (!self.ready || first == next),
                        "Missing terminal output"
                    );
                    self.after_gap = false;
                }
                let encoded = data["data"]
                    .as_str()
                    .or_else(|| data.as_str())
                    .ok_or_else(|| anyhow!("Missing terminal bytes"))?;
                let bytes = base64::engine::general_purpose::STANDARD.decode(encoded)?;
                if !bytes.is_empty() {
                    if data["replay"].as_bool() == Some(true) {
                        self.writer.receive_replay(&bytes);
                    } else {
                        self.writer.receive(&bytes);
                    }
                }
                if let Some(sequence) = sequence {
                    self.cursor = sequence;
                }
                self.pending_bytes += bytes.len();
                // Bound the native async write queue during sustained output.
                if self.ready && self.pending_bytes >= 256 * 1024 {
                    self.writer.drain();
                    self.pending_bytes = 0;
                }
            }
            "terminalExited" => {
                // GPUI owns exit status. Ghostty's process-exit API can
                // overwrite a successful short command with a local launch
                // failure and a misleading "press any key" prompt.
                self.writer.set_read_only(true);
                self.writer.drain();
                let code = data["exitCode"].as_u64().and_then(|n| n.try_into().ok());
                return Ok(Some(End::Exited(code)));
            }
            "terminalError" => bail!("{}", data.as_str().unwrap_or("Terminal transport failed")),
            _ => {}
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resize_storm_preserves_input_order_and_chunk_boundaries() {
        let mut queue = VecDeque::new();
        for cols in 1..=70 {
            buffer(&mut queue, Action::Resize(cols, 24));
        }
        let paste: Vec<u8> = (0..=255).cycle().take(WRITE_CHUNK + 3).collect();
        buffer(&mut queue, Action::Input(paste.clone(), 0));
        buffer(&mut queue, Action::Input(vec![b'\r'], 0));
        buffer(&mut queue, Action::Resize(81, 24));
        buffer(&mut queue, Action::Resize(82, 24));
        buffer(&mut queue, Action::Terminate);
        buffer(&mut queue, Action::Resize(83, 24));

        let [
            Action::Resize(70, 24),
            Action::Input(first, 0),
            Action::Input(last, 0),
            Action::Resize(82, 24),
            Action::Terminate,
            Action::Resize(83, 24),
        ] = queue.make_contiguous()
        else {
            panic!("terminal actions were reordered");
        };
        assert_eq!(first, &paste[..WRITE_CHUNK]);
        assert_eq!(last, &[0, 1, 2, b'\r']);
    }

    #[test]
    fn reconnect_retires_old_callbacks_without_resuming_a_paused_gate() {
        let gate = InputGate::default();
        let previous = gate.generation().unwrap();
        gate.retire();
        assert_ne!(gate.generation().unwrap(), previous);
        gate.pause();
        gate.retire();
        assert_eq!(gate.generation(), None);
    }

    #[test]
    fn resume_never_batches_old_enter_with_fresh_input() {
        let gate = InputGate::default();
        let old = gate.generation().unwrap();
        let mut queue = VecDeque::new();
        buffer(&mut queue, Action::Input(vec![b'\r'], old));
        gate.pause();
        assert!(gate.generation().is_none());
        gate.resume();
        let fresh = gate.generation().unwrap();
        buffer(&mut queue, Action::Input(vec![b'x'], fresh));
        assert_ne!(fresh, old);
        assert!(matches!(
            queue.make_contiguous(),
            [Action::Input(_, before), Action::Input(bytes, after)]
                if *before == old && *after == fresh && bytes.as_slice() == b"x"
        ));
    }

    #[test]
    fn rejected_pastes_do_not_send_prefixes_or_leak_input_capacity() {
        let (actions, receiver) = bounded(1);
        let connection = Connection {
            input_gate: Arc::default(),
            actions,
            queued_bytes: Arc::new(AtomicUsize::new(MAX_INPUT_BYTES - 1)),
            _stop: bounded(1).0,
        };
        assert!(!connection.send(Action::Input(vec![1, 2], 0)));
        assert!(receiver.try_recv().is_err());
        assert!(connection.send(Action::Resize(80, 24)));
        assert_eq!(connection.input_gate.generation(), None);
        connection.input_gate.resume();
        assert!(!connection.send(Action::Input(vec![3], 2)));
        let _ = receiver.try_recv().unwrap();
        assert_eq!(connection.input_gate.generation(), None);
        connection.input_gate.resume();
        // A callback queued before the interruption must never submit Enter.
        assert!(!connection.send(Action::Input(vec![b'\r'], 2)));
        assert!(connection.send(Action::Input(vec![4], 4)));
        assert_eq!(
            connection.queued_bytes.load(Ordering::Relaxed),
            MAX_INPUT_BYTES
        );
    }
}
