//! One serial consumer per surface. The daemon owns the child, and only the
//! output sequence actually handed to this emulator can be used for resume.
use std::path::PathBuf;

use anyhow::{Result, anyhow, bail, ensure};
use base64::Engine as _;
use crossbeam_channel::{Receiver, Sender, bounded, select};
use futures::channel::mpsc::UnboundedSender;
use launcher_client::{Command, DaemonClient, DaemonSupervisor, WireDriverEvent};
use uuid::Uuid;

use super::ghostty::GhosttyWriter;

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
    State(Status),
    Gap,
    Failed(String),
}

pub(super) enum Action {
    Input(Vec<u8>),
    Resize(u16, u16),
    TakeControl,
    KeepAlive(bool),
    Terminate,
}

pub(super) struct Connection {
    actions: Sender<Action>,
    _stop: Sender<()>,
}

impl Connection {
    pub fn start(
        daemon: DaemonSupervisor,
        terminal: Uuid,
        existing: Option<Uuid>,
        cwd: PathBuf,
        size: (u16, u16),
        writer: GhosttyWriter,
        updates: UnboundedSender<Update>,
    ) -> Result<Self> {
        let (actions, input) = bounded(512);
        let (stop, shutdown) = bounded(1);
        std::thread::Builder::new()
            .name("launcher-terminal".into())
            .spawn(move || {
                let clients = daemon.subscribe_clients();
                drop(daemon);
                let mut stream = Stream {
                    terminal,
                    runtime: existing.unwrap_or_else(Uuid::new_v4),
                    cwd,
                    size,
                    writer,
                    input,
                    shutdown,
                    updates,
                    cursor: 0,
                    writable: true,
                    keep_alive: false,
                    pending_bytes: 0,
                    ready: false,
                    after_gap: false,
                };
                if let Err(error) = stream.run(clients, existing.is_none()) {
                    stream.publish(Update::Failed(error.to_string()));
                }
            })?;
        Ok(Self {
            actions,
            _stop: stop,
        })
    }

    pub fn send(&self, action: Action) -> bool {
        self.actions.try_send(action).is_ok()
    }
}

struct Stream {
    terminal: Uuid,
    runtime: Uuid,
    cwd: PathBuf,
    size: (u16, u16),
    writer: GhosttyWriter,
    input: Receiver<Action>,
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

    fn run(&mut self, clients: Receiver<DaemonClient>, mut create: bool) -> Result<()> {
        let mut epoch = None;
        loop {
            let client = select! {
                recv(self.shutdown) -> _ => return Ok(()),
                recv(clients) -> client => client?,
            };
            if client.is_disconnected() {
                continue;
            }
            let info = client.daemon_info();
            if epoch.is_some() && info.epoch != epoch {
                self.publish(Update::State(Status::Exited(None)));
                return Ok(());
            }
            epoch = info.epoch;
            let managed = info.capabilities.iter().any(|c| c == "terminalV2");
            ensure!(
                managed || create,
                "This daemon cannot reconnect to a terminal"
            );
            loop {
                // New transport or overflow: never replay keystrokes queued
                // while the previous subscription was going away.
                while let Ok(action) = self.input.try_recv() {
                    if let Action::Resize(cols, rows) = action {
                        self.size = (cols, rows);
                    }
                }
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
        if !managed {
            self.writable = true;
            self.ready = true;
            self.connected(false);
        }
        loop {
            select! {
                recv(self.shutdown) -> _ => {
                    let command = if managed { Command::DetachTerminal } else { Command::CloseTerminal };
                    let _ = client.notify(self.terminal, self.runtime, command);
                    return Ok(End::Closed);
                }
                recv(self.input) -> action => {
                    let Ok(action) = action else {
                        // The shutdown sender is dropped with the action sender.
                        continue;
                    };
                    match action {
                        Action::Resize(cols, rows) => {
                            if self.size == (cols, rows) { continue; }
                            self.size = (cols, rows);
                            if self.ready && self.writable { self.resize(client)?; }
                        }
                        Action::Input(data) if self.ready && self.writable => {
                            client.notify(self.terminal, self.runtime, Command::WriteTerminal {data})?;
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
                            client.request(self.terminal, self.runtime, Command::SetTerminalKeepAlive { keep_alive })?;
                        }
                        _ => {}
                    }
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
