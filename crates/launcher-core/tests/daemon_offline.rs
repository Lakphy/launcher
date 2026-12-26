//! A real WebSocket and Codex driver, with a local script in place of a provider.
//! Run in a separate process so the shell, database, HOME and cache are isolated.
#![cfg(unix)]

use anyhow::{Context, Result, bail, ensure};
use launcher_core::{
    DaemonSettingsStore, ServerOptions, daemon::LauncherBackend, persistence::StateStore, serve,
};
use launcher_protocol::{
    ClientMessage, Command, PROTOCOL_VERSION, Request, ResponseOutcome, ResponsePayload,
    SequencedEvent, ServerMessage, WireDriverStartOptions,
    model::{AgentSession, Project, ProviderKind, QueuedMessage, SessionStatus},
};
use rusqlite::{Connection, OpenFlags};
use serde_json::json;
use std::{
    fs,
    io::Read,
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket};
use uuid::Uuid;

const TIMEOUT: Duration = Duration::from_secs(6);
const PROMPT: &str = "probe-prompt";

// Only bash builtins. No real CLI, provider login, title generation or network.
// Hold the response until the submitting WS has closed and the server has
// dropped its TCP stream. The fixture keeps running afterwards for AttachSession.
const FAKE: &str = r#"#!/bin/bash
[[ "$1" == app-server && "$2" == --stdio ]] || exit 20
while IFS= read -r request; do
  case "$request" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"id":0,"result":{}}' ;;
    *'"method":"thread/resume"'*)
      printf '%s\n' '{"id":1,"result":{"thread":{"id":"fixture-thread","turns":[]}}}' ;;
    *'"method":"turn/start"'*)
      [[ "$request" == *probe-prompt* ]] || exit 21
      printf '%s\n' submitted >> submissions
      for i in 1 2 3 4 5 6; do
        [[ -f disconnected ]] && break
        IFS= read -r -t 1 ignored || :
      done
      [[ -f disconnected ]] || exit 22
      printf '%s\n' '{"id":11,"result":{"turn":{"id":"fixture-turn"}}}' \
        '{"method":"turn/started","params":{"threadId":"fixture-thread","turn":{"id":"fixture-turn"}}}'
      if [[ -f child ]]; then
        printf -v padding '%0600000d' 0
        printf '%s\n' \
          '{"method":"item/completed","params":{"threadId":"fixture-thread","item":{"type":"subAgentActivity","agentPath":"/root/check","agentThreadId":"helper","kind":"started","id":"spawn"}}}' \
          '{"method":"turn/started","params":{"threadId":"helper","turn":{"id":"child-turn"}}}' \
          '{"method":"item/completed","params":{"threadId":"helper","item":{"type":"agentMessage","id":"long-text","text":"开头'"$padding"'末尾"}}}' \
          '{"method":"item/agentMessage/delta","params":{"threadId":"fixture-thread","itemId":"message","delta":"offline-"}}' \
          '{"method":"item/started","params":{"threadId":"helper","item":{"type":"commandExecution","command":"pwd","id":"work"}}}' \
          '{"method":"item/completed","params":{"threadId":"helper","item":{"type":"agentMessage","id":"child-text","text":"found"}}}' \
          '{"method":"item/agentMessage/delta","params":{"threadId":"fixture-thread","itemId":"message","delta":"assistant"}}' \
          '{"method":"item/completed","params":{"threadId":"fixture-thread","item":{"type":"agentMessage","id":"message","text":"offline-assistant"}}}'
      else
        printf '%s\n' '{"method":"item/agentMessage/delta","params":{"threadId":"fixture-thread","delta":"offline-assistant"}}'
      fi
      if [[ -f approval ]]; then
        printf '%s\n' '{"id":47,"method":"item/commandExecution/requestApproval","params":{"threadId":"fixture-thread","command":"prior"}}'
        printf '%s\n' '{"id":48,"method":"item/commandExecution/requestApproval","params":{"threadId":"fixture-thread","command":"test"}}'
        while IFS= read -r -t 6 answer; do
          [[ "$answer" == *'"id":48'* ]] && break
        done
        [[ "$answer" == *'"id":48'* && "$answer" == *'"decision":"decline"'* ]] || exit 24
        while IFS= read -r -t 6 answer; do
          [[ "$answer" == *'"id":47'* ]] && break
        done
        [[ "$answer" == *'"id":47'* && "$answer" == *'"decision":"decline"'* ]] || exit 25
      fi
      printf '%s\n' '{"method":"turn/completed","params":{"threadId":"fixture-thread","turn":{"id":"fixture-turn","status":"completed"}}}'
      : > emitted ;;
    *'"method":"turn/interrupt"'*)
      [[ "$request" == *'"threadId":"helper"'* && "$request" == *'"turnId":"child-turn"'* ]] || exit 30
      printf '%s\n' '{"method":"turn/completed","params":{"threadId":"helper","turn":{"id":"child-turn","status":"interrupted"}}}' ;;
  esac
done
"#;

// A queued turn must work in a project with Git metadata even when Git is
// unavailable. Record attempts as well as failed commands so retries are visible.
const UNEXPECTED_GIT: &str = r#"#!/bin/bash
printf '%s\n' "$*" >> "$HOME/git-invocations"
exit 128
"#;

struct Wire {
    socket: WebSocket<TcpStream>,
    events: Vec<SequencedEvent>,
}

impl Wire {
    fn open(addr: SocketAddr, token: &str) -> Result<Self> {
        Self::open_with_runtime(addr, token, false)
    }
    fn open_with_runtime(addr: SocketAddr, token: &str, managed: bool) -> Result<Self> {
        let stream = TcpStream::connect_timeout(&addr, TIMEOUT)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        let url = format!("ws://{addr}/v1");
        let (socket, _) = tungstenite::client::client(url.as_str(), stream)
            .map_err(|e| anyhow::anyhow!("WebSocket handshake: {e}"))?;
        let mut wire = Self {
            socket,
            events: vec![],
        };
        wire.send(ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: token.to_owned(),
            client_id: Uuid::new_v4(),
            resume_from: vec![],
            resume_pages: None,
            probe_only: None,
            supports_resync: Some(true),
            expected_instance_id: None,
            expected_store_id: None,
            supports_chunks: None,
            supports_provider_receipts: None,
            supports_daemon_runtime: managed.then_some(true),
            transfer_only: None,
        })?;
        ensure!(
            matches!(wire.read()?, ServerMessage::Hello { .. }),
            "missing hello"
        );
        Ok(wire)
    }
    fn send(&mut self, message: ClientMessage) -> Result<()> {
        self.socket
            .send(Message::Text(serde_json::to_string(&message)?.into()))?;
        Ok(())
    }
    fn read(&mut self) -> Result<ServerMessage> {
        let message = self.socket.read()?;
        Ok(serde_json::from_str(message.to_text()?)?)
    }
    fn request(
        &mut self,
        session_id: Uuid,
        runtime_id: Uuid,
        command: Command,
    ) -> Result<ResponsePayload> {
        self.request_with_id(Uuid::new_v4(), session_id, runtime_id, command)
    }
    fn request_with_id(
        &mut self,
        id: Uuid,
        session_id: Uuid,
        runtime_id: Uuid,
        command: Command,
    ) -> Result<ResponsePayload> {
        let operation = command.operation_name();
        let started = Instant::now();
        self.send(ClientMessage::Request(Request {
            request_id: id,
            session_id,
            runtime_id,
            command,
        }))
        .with_context(|| format!("sending {operation}"))?;
        let end = Instant::now() + TIMEOUT;
        while Instant::now() < end {
            match self
                .read()
                .with_context(|| format!("waiting for {operation} after {:?}", started.elapsed()))?
            {
                ServerMessage::Event(event) => self.events.push(event),
                ServerMessage::Response {
                    request_id,
                    outcome,
                } if request_id == id => {
                    if started.elapsed() >= Duration::from_millis(100) {
                        eprintln!("offline {operation} took {:?}", started.elapsed());
                    }
                    return match outcome {
                        ResponseOutcome::Ok { payload } => Ok(payload),
                        ResponseOutcome::Error { error } => bail!("RPC: {}", error.message),
                    };
                }
                _ => {}
            }
        }
        bail!(
            "fixture {operation} timed out after {:?}",
            started.elapsed()
        )
    }
    fn close(mut self) -> Result<()> {
        self.socket.close(None)?;
        // The real server drops the stream after unsubscribing from the hub.
        let mut chunk = [0_u8; 4096];
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            match self.socket.get_mut().read(&mut chunk) {
                Ok(0) => return Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => return Ok(()),
                Err(error) => return Err(error.into()),
                _ => {}
            }
        }
        bail!("fixture server did not close the stream")
    }
}

#[test]
fn offline_turn() -> Result<()> {
    if std::env::var_os("LAUNCHER_OFFLINE_TEST_CHILD").is_some() {
        let root = std::env::current_dir()?;
        run_fixture(&root, Scenario::Single)?;
        run_fixture(&root, Scenario::Subagent)?;
        run_fixture(&root, Scenario::OfflineApproval)?;
        run_fixture(&root, Scenario::DelayedQueue)?;
        run_fixture(&root, Scenario::Unseeded)?;
        run_fixture(&root, Scenario::Queued)?;
        run_fixture(&root, Scenario::PassiveObserver)?;
        run_fixture(&root, Scenario::FrozenSubmitter)?;
        return run_fixture(&root, Scenario::OwnerLeavesAfterTurn);
    }
    let root = std::env::temp_dir().join(format!("launcher-offline-{}", Uuid::new_v4()));
    fs::create_dir(&root)?;
    let git = root.join("git");
    fs::write(&git, UNEXPECTED_GIT)?;
    fs::set_permissions(&git, fs::Permissions::from_mode(0o700))?;
    let status = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "offline_turn", "--nocapture"])
        .current_dir(&root)
        .env_clear()
        .env("LAUNCHER_OFFLINE_TEST_CHILD", "1")
        .env("HOME", &root)
        .env("SHELL", "/bin/bash")
        .env("PATH", &root)
        .env("TMPDIR", &root)
        .status();
    let git_invocations = fs::read_to_string(root.join("git-invocations")).unwrap_or_default();
    fs::remove_dir_all(&root)?;
    ensure!(
        git_invocations.is_empty(),
        "unexpected Git commands during provider turns: {git_invocations}"
    );
    ensure!(status?.success(), "offline daemon fixture failed");
    Ok(())
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Scenario {
    Single,
    Subagent,
    OfflineApproval,
    DelayedQueue,
    Unseeded,
    Queued,
    PassiveObserver,
    FrozenSubmitter,
    OwnerLeavesAfterTurn,
}

fn run_fixture(root: &Path, scenario: Scenario) -> Result<()> {
    let queue = matches!(
        scenario,
        Scenario::Queued
            | Scenario::PassiveObserver
            | Scenario::FrozenSubmitter
            | Scenario::OwnerLeavesAfterTurn
            | Scenario::DelayedQueue
    );
    println!("offline scenario={scenario:?}");
    let dir = root.join(format!("offline-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir)?;
    let dir = dir.canonicalize()?;
    if scenario == Scenario::OfflineApproval {
        fs::write(dir.join("approval"), b"")?;
    }
    if scenario == Scenario::Queued {
        fs::create_dir(dir.join(".git"))?;
    }
    if scenario == Scenario::Subagent {
        fs::write(dir.join("child"), b"")?;
    }
    let binary = dir.join("fixture-codex");
    fs::write(&binary, FAKE)?;
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700))?;
    let db = dir.join("app.db");
    let settings = DaemonSettingsStore::open(dir.join("settings.json"))?;
    let mut config = settings.get();
    config
        .provider_binary_overrides
        .insert(ProviderKind::Codex, binary.to_string_lossy().into_owned());
    settings.replace(config)?;
    let backend = Arc::new(LauncherBackend::new(
        settings,
        StateStore::daemon(db.clone()),
    )?);
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let token = Uuid::new_v4().to_string();
    let server = {
        let shutdown = shutdown.clone();
        let token = token.clone();
        let backend = backend.clone();
        thread::spawn(move || serve(listener, token, backend, shutdown, ServerOptions::default()))
    };

    let project = Project::from_path(dir.clone());
    let mut session = AgentSession::new(project.id, ProviderKind::Codex);
    let turn = session.begin_turn(PROMPT);
    let sid = session.id;
    let rid = Uuid::new_v4();
    let mid = session.messages[0].id;
    session.status = SessionStatus::Working;
    let follow_up = QueuedMessage::new("probe-prompt-next");
    let composing = session.clone();
    let expected_turns = if queue {
        if scenario != Scenario::DelayedQueue {
            session.queued_messages.push(follow_up.clone());
        }
        2
    } else {
        1
    };
    let op = Uuid::new_v4();
    let command = Command::Prompt {
        context: None,
        prompt: PROMPT.to_string(),
        turn_id: Some(turn),
        message_id: Some(mid),
    };
    let probe = (|| -> Result<(u64, Uuid)> {
        let mut first =
            Wire::open_with_runtime(addr, &token, scenario == Scenario::FrozenSubmitter)
                .context("connecting submitting client")?;
        if scenario != Scenario::Unseeded {
            let ResponsePayload::TaskStateSaved { sessions } = first.request(
                Uuid::nil(),
                Uuid::nil(),
                Command::SaveTaskState {
                    compact_ack: None,
                    projects: vec![project],
                    live_session_ids: vec![sid],
                    sessions: vec![session],
                },
            )?
            else {
                bail!("initial save failed")
            };
            ensure!(sessions.len() == 1 && sessions[0].messages.len() == 1);
        }
        let options = WireDriverStartOptions {
            provider: "codex".into(),
            binary,
            cwd: dir.clone(),
            mode: "fullAccess".into(),
            model: None,
            reasoning_effort: None,
            service_tier: None,
            context_window: None,
            agent_preset: None,
            computer_use_enabled: false,
            provider_cursor: Some(json!({"provider":"codex","threadId":"fixture-thread"})),
        };
        ensure!(matches!(
            first.request(sid, rid, Command::Start { options })?,
            ResponsePayload::Started { .. }
        ));
        for _ in 0..2 {
            ensure!(matches!(
                first.request_with_id(op, sid, rid, command.clone())?,
                ResponsePayload::Ack
            ));
        }
        // v9 reconnects may supply a fresh request ID for the same turn.
        ensure!(matches!(
            first.request(sid, rid, command.clone())?,
            ResponsePayload::Ack
        ));
        let conflict = first
            .request_with_id(
                op,
                sid,
                rid,
                Command::Prompt {
                    context: None,
                    prompt: "different submission".to_string(),
                    turn_id: Some(turn),
                    message_id: Some(mid),
                },
            )
            .unwrap_err();
        ensure!(conflict.to_string().contains("different parameters"));
        let observer = if scenario == Scenario::PassiveObserver {
            // Neither an exact retry nor a legacy retry with a fresh RPC ID
            // owns the original prompt's queue. Stay online while it drains.
            let mut observer = Wire::open(addr, &token).context("connecting observer")?;
            for id in [op, Uuid::new_v4()] {
                ensure!(matches!(
                    observer.request_with_id(id, sid, rid, command.clone())?,
                    ResponsePayload::Ack
                ));
            }
            Some(observer)
        } else {
            None
        };
        let mut frozen = None;
        if scenario == Scenario::FrozenSubmitter {
            // Keep the submitting socket alive but never read another frame
            // until the daemon committed both turns independently.
            frozen = Some(first);
            fs::write(dir.join("disconnected"), b"")?;
        } else if matches!(
            scenario,
            Scenario::OwnerLeavesAfterTurn | Scenario::DelayedQueue
        ) {
            fs::write(dir.join("disconnected"), b"")?;
            loop {
                if let ServerMessage::Event(event) = first.read()?
                    && event.event.kind == "turnFinished"
                {
                    break;
                }
            }
            // The session gate ensures the online queue decision is complete.
            first.request(sid, rid, Command::SessionHead)?;
            ensure!(fs::read_to_string(dir.join("submissions"))?.lines().count() == 1);
            if scenario == Scenario::DelayedQueue {
                // The first turn settled before the writer could commit a
                // follow-up typed while streaming. Its owner is still online.
                let save = |snapshot: &AgentSession| Command::SaveTaskState {
                    compact_ack: Some(true),
                    projects: vec![],
                    live_session_ids: vec![],
                    sessions: vec![snapshot.clone()],
                };
                let mut delayed = composing;
                delayed.updated_at -= 1;
                delayed.title = "stale title".into();
                // Remove the first follow-up while the same sequence is
                // still displayed. The daemon must honor this cancellation
                // before taking over the queue on disconnect.
                let mut cancelled = delayed.clone();
                cancelled
                    .queued_messages
                    .push(QueuedMessage::new("probe-prompt-cancelled"));
                let mut old = cancelled.clone();
                old.updated_at -= 2;
                for snapshot in [&cancelled, &old] {
                    ensure!(matches!(
                        first.request(Uuid::nil(), Uuid::nil(), save(snapshot))?,
                        ResponsePayload::Ack
                    ));
                }
                let mut other = Wire::open(addr, &token)?;
                old.queued_messages.clear();
                old.updated_at += 1;
                first.request(Uuid::nil(), Uuid::nil(), save(&old))?;
                ensure!(
                    matches!(
                        other.request(sid, Uuid::nil(), Command::HydrateSession { session_id: sid })?,
                        ResponsePayload::Session { session: Some(task) } if task.queued_messages.len() == 1
                    ),
                    "older queue echo lowered the cancellation watermark"
                );
                ensure!(matches!(
                    first.request(Uuid::nil(), Uuid::nil(), save(&delayed))?,
                    ResponsePayload::Ack
                ));
                ensure!(
                    matches!(
                        other.request(sid, Uuid::nil(), Command::HydrateSession { session_id: sid })?,
                        ResponsePayload::Session { session: Some(task) } if task.queued_messages.is_empty()
                    ),
                    "cancelled follow-up remained queued after acknowledgement"
                );
                delayed.queued_messages.push(follow_up.clone());
                for snapshot in [&delayed, &delayed, &cancelled] {
                    ensure!(matches!(
                        first.request(Uuid::nil(), Uuid::nil(), save(snapshot))?,
                        ResponsePayload::Ack
                    ));
                }
                let mut before = delayed.clone();
                before.queued_messages.clear();
                other.request(Uuid::nil(), Uuid::nil(), save(&before))?;
                other.close()?;
                before.updated_at -= 1;
                first.request(Uuid::nil(), Uuid::nil(), save(&before))?;
                let ResponsePayload::Session {
                    session: Some(latest),
                } = first.request(
                    sid,
                    Uuid::nil(),
                    Command::HydrateSession { session_id: sid },
                )?
                else {
                    bail!("missing merged queue")
                };
                ensure!(
                    latest.queued_messages.len() == 1
                        && latest.queued_messages[0].id == follow_up.id,
                    "delayed save acknowledged but new queued message missing or duplicated"
                );
                ensure!(latest.title != delayed.title && latest.updated_at > delayed.updated_at);
                ensure!(
                    latest.messages[1].content == "offline-assistant"
                        && latest.status == SessionStatus::Idle
                );
            }
            first.close().context("closing queue owner")?;
        } else {
            first.close().context("disconnecting submitting client")?;
            fs::write(dir.join("disconnected"), b"")?;
        }
        let deadline = Instant::now() + TIMEOUT;
        if scenario == Scenario::OfflineApproval {
            let mut approver = Wire::open(addr, &token)?;
            // The client's usual replay filter skips all frames already in
            // the hydrated cursor, including the pending approval.
            let cursor = loop {
                let ResponsePayload::Session {
                    session: Some(task),
                } = approver.request(
                    sid,
                    Uuid::nil(),
                    Command::HydrateSession { session_id: sid },
                )?
                else {
                    bail!("missing pending session")
                };
                // A second frame may arrive while the older hydration
                // response is in flight. Wait until the snapshot covers both.
                if task.status == SessionStatus::Waiting
                    && let Some(cursor) = task.runtime_event_cursor
                    && approver
                        .events
                        .iter()
                        .filter(|e| e.event.kind == "permission" && e.sequence <= cursor.sequence)
                        .count()
                        == 2
                {
                    break cursor;
                }
                ensure!(
                    Instant::now() < deadline,
                    "no pending approval, status={:?}, events={:?}",
                    task.status,
                    approver
                        .events
                        .iter()
                        .map(|e| &e.event.kind)
                        .collect::<Vec<_>>()
                );
                thread::sleep(Duration::from_millis(20));
            };
            let ResponsePayload::SessionRuntime {
                runtime_id: Some(active),
                pending_challenges: Some(pending),
                ..
            } = approver.request(sid, Uuid::nil(), Command::AttachSession)?
            else {
                bail!("missing approval on reattach")
            };
            ensure!(active == rid && pending.len() == 2);
            let challenge = &pending[1];
            ensure!(
                challenge.epoch == cursor.epoch
                    && challenge.runtime_id == rid
                    && challenge.session_id == sid
                    && challenge.sequence == cursor.sequence
            );
            ensure!(
                challenge.event.kind == "permission"
                    && challenge.event.payload["requestId"] == "48"
            );
            approver.request(
                sid,
                rid,
                Command::Respond {
                    request_id: "48".into(),
                    option_id: "decline".into(),
                },
            )?;
            // Only one approval is visible at a time. Completing the latest
            // must bring back its predecessor without a second reconnect.
            ensure!(
                approver.events.iter().any(|e| e.sequence > cursor.sequence
                    && e.event.kind == "permission"
                    && e.event.payload["requestId"] == "47"),
                "earlier pending approval was hidden"
            );
            approver.request(
                sid,
                rid,
                Command::Respond {
                    request_id: "47".into(),
                    option_id: "decline".into(),
                },
            )?;
            ensure!(
                matches!(approver.request(sid, Uuid::nil(), Command::AttachSession)?,
                ResponsePayload::SessionRuntime { pending_challenges: Some(pending), .. } if pending.is_empty())
            );
            approver.close()?;
        }
        // Observe committed transactions from a separate read-only connection.
        // Do not subscribe or hydrate until the provider has finished offline.
        let reader = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        loop {
            let completed: usize = reader.query_row("SELECT count(*) FROM operations WHERE kind='prompt' AND phase='completed' AND session_id=?1", [sid.to_string()], |r|r.get(0))?;
            if completed == expected_turns && dir.join("emitted").exists() {
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "expected {expected_turns} durable turns while disconnected, got {completed}"
            );
            thread::sleep(Duration::from_millis(20));
        }
        ensure!(dir.join("emitted").exists());
        ensure!(
            fs::read_to_string(dir.join("submissions"))?.lines().count() == expected_turns,
            "duplicate provider submission"
        );
        drop(reader);
        if let Some(owner) = frozen {
            owner.close()?;
        }
        if let Some(observer) = observer {
            observer.close()?;
        }
        let mut second = Wire::open(addr, &token).context("reconnecting after submission")?;
        let ResponsePayload::SessionRuntime {
            runtime_id: Some(active),
            subagents,
            ..
        } = second.request(sid, Uuid::nil(), Command::AttachSession)?
        else {
            bail!("runtime lost when submitting client disconnected")
        };
        ensure!(active == rid);
        if scenario == Scenario::Subagent {
            let frames = subagents.context("missing child snapshot")?;
            ensure!(
                frames.len() == 1 && frames[0].runtime_id == rid && frames[0].session_id == sid
            );
            let item = &frames[0].event.payload;
            ensure!(item["key"]["providerId"] == "helper" && item["canStop"] == true);
            ensure!(
                item["output"]
                    .as_str()
                    .is_some_and(|log| log.contains("pwd") && log.contains("found"))
            );
            ensure!(item["controlId"] == "child-turn");
            ensure!(item["outputTruncated"] == true);
            let stale = second.request(
                sid,
                rid,
                Command::StopBackgroundWork {
                    key: item["key"].clone(),
                    control_id: "previous-turn".into(),
                },
            );
            ensure!(matches!(stale, Err(ref error) if error.to_string().starts_with("RPC:")));
            second.request(
                sid,
                rid,
                Command::StopBackgroundWork {
                    key: item["key"].clone(),
                    control_id: "child-turn".into(),
                },
            )?;
            loop {
                let ResponsePayload::SessionRuntime {
                    subagents: Some(children),
                    ..
                } = second.request(sid, Uuid::nil(), Command::AttachSession)?
                else {
                    bail!("missing stop state")
                };
                if children.iter().any(|f| {
                    f.event.payload["status"] == "stopped" && f.event.payload["canStop"] == false
                }) {
                    break;
                }
                ensure!(
                    Instant::now() < deadline,
                    "only the requested child should be interrupted"
                );
                thread::sleep(Duration::from_millis(20));
            }
            ensure!(
                !second
                    .events
                    .iter()
                    .any(|frame| frame.event.kind == "backgroundWork"
                        && frame.event.payload["type"] == "stopFailed")
            );
        }
        let ResponsePayload::Session {
            session: Some(hydrated),
        } = second.request(
            sid,
            Uuid::nil(),
            Command::HydrateSession { session_id: sid },
        )?
        else {
            bail!("could not hydrate live task")
        };
        let events = second
            .events
            .iter()
            .filter(|event| event.session_id == sid && event.runtime_id == rid)
            .map(|event| &event.event)
            .collect::<Vec<_>>();
        let text = events
            .iter()
            .filter(|e| e.kind == "textDelta")
            .filter_map(|e| e.payload.as_str())
            .collect::<String>()
            == "offline-assistant".repeat(expected_turns);
        let done = events
            .iter()
            .any(|e| e.kind == "turnFinished" && e.payload["success"] == true);
        println!(
            "offline initial=1 same_runtime=true late_events={:?} assistant_delta={} completed={} live_messages={} live_status={:?}",
            events.iter().map(|e| &e.kind).collect::<Vec<_>>(),
            text,
            done,
            hydrated.messages.len(),
            hydrated.status
        );
        ensure!(
            text && done,
            "expected offline assistant output and completion in replay"
        );
        ensure!(
            hydrated.messages.len() == expected_turns * 2
                && hydrated.messages[1].content == "offline-assistant"
                && hydrated.status == SessionStatus::Idle,
            "offline live projection was not durable"
        );
        ensure!(hydrated.queued_messages.is_empty());
        if queue {
            ensure!(
                hydrated.messages[2].id == follow_up.id
                    && hydrated.messages[3].content == "offline-assistant"
            );
        }
        // A v9 queue consumer can race the offline worker. A stable message
        // identity cannot be submitted twice, even with a new turn ID.
        if queue {
            ensure!(
                second
                    .request(
                        sid,
                        rid,
                        Command::Prompt {
                            context: None,
                            prompt: follow_up.content.clone(),
                            turn_id: Some(Uuid::new_v4()),
                            message_id: Some(follow_up.id)
                        }
                    )
                    .is_err()
            );
        }
        let assistant = hydrated.messages[1].id;
        let mut stale = hydrated.clone();
        stale.runtime_event_cursor = None;
        stale.messages[1].id = Uuid::new_v4();
        stale.messages[1].content = "locally duplicated output".into();
        let ResponsePayload::TaskStateSaved { sessions } = second.request(
            Uuid::nil(),
            Uuid::nil(),
            Command::SaveTaskState {
                compact_ack: None,
                projects: vec![],
                live_session_ids: vec![],
                sessions: vec![stale],
            },
        )?
        else {
            bail!("legacy write was not reconciled")
        };
        ensure!(
            sessions[0].messages[1].id == assistant
                && sessions[0].messages[1].content == "offline-assistant"
        );
        if scenario == Scenario::Single {
            // Two clients have the same cursor. A queues a message. B saves
            // its earlier view twice with a *later* wall clock and compact
            // receipts. Neither request is evidence that B saw or cancelled it.
            let mut other = Wire::open(addr, &token)?;
            let ResponsePayload::Session {
                session: Some(mut older),
            } = other.request(
                sid,
                Uuid::nil(),
                Command::HydrateSession { session_id: sid },
            )?
            else {
                bail!("second client could not hydrate")
            };
            let save = |s: AgentSession| Command::SaveTaskState {
                compact_ack: Some(true),
                projects: vec![],
                live_session_ids: vec![],
                sessions: vec![s],
            };
            let mut queued = hydrated.clone();
            queued.updated_at += 1;
            let queued_id = follow_up.id;
            queued.queued_messages.push(follow_up.clone());
            ensure!(matches!(
                second.request(sid, Uuid::nil(), save(queued))?,
                ResponsePayload::Ack
            ));
            older.updated_at += 2;
            for _ in 0..2 {
                ensure!(matches!(
                    other.request(sid, Uuid::nil(), save(older.clone()))?,
                    ResponsePayload::Ack
                ));
            }
            let ResponsePayload::Session {
                session: Some(mut observed),
            } = other.request(
                sid,
                Uuid::nil(),
                Command::HydrateSession { session_id: sid },
            )?
            else {
                bail!("queue was not hydrated")
            };
            ensure!(
                observed.queued_messages.len() == 1 && observed.queued_messages[0].id == queued_id,
                "unobserved queue was overwritten by an unrelated save"
            );
            observed.queued_messages.clear();
            observed.updated_at += 1;
            other.request(sid, Uuid::nil(), save(observed))?;
            let ResponsePayload::Session {
                session: Some(after),
            } = second.request(
                sid,
                Uuid::nil(),
                Command::HydrateSession { session_id: sid },
            )?
            else {
                bail!("could not reload edits")
            };
            ensure!(
                after.queued_messages.is_empty(),
                "explicit removal should persist"
            );
            other.close()?;
        }
        let ResponsePayload::SessionHead {
            revision,
            deleted: false,
            ..
        } = second.request(sid, Uuid::nil(), Command::SessionHead)?
        else {
            bail!("no session head")
        };
        ensure!(revision > 0);
        let mut edited = hydrated;
        edited.title = "committed title".to_string();
        let edit = Command::CommitSession {
            expected_revision: revision,
            session: edited,
        };
        let edit_id = Uuid::new_v4();
        for _ in 0..2 {
            ensure!(
                matches!(second.request_with_id(edit_id,sid,Uuid::nil(),edit.clone())?,ResponsePayload::SessionHead{revision:r,..} if r==revision+1)
            );
        }
        let conflict = second.request(sid, Uuid::nil(), edit).unwrap_err();
        ensure!(conflict.to_string().contains("revision conflict"));
        ensure!(fs::read_to_string(dir.join("submissions"))?.lines().count() == expected_turns);
        second.request(sid, rid, Command::CloseSession)?;
        second.close()?;
        Ok((revision + 1, assistant))
    })();
    if let Err(error) = &probe {
        eprintln!(
            "offline {scenario:?}: {error:#} (submitted={}, disconnected={}, emitted={})",
            dir.join("submissions").exists(),
            dir.join("disconnected").exists(),
            dir.join("emitted").exists(),
        );
    }
    shutdown.store(true, Ordering::Release);
    server
        .join()
        .map_err(|_| anyhow::anyhow!("offline server panicked"))??;
    let (revision, assistant) = probe?;
    let deadline = Instant::now() + TIMEOUT;
    while Arc::strong_count(&backend) != 1 {
        ensure!(Instant::now() < deadline, "server did not release backend");
        thread::sleep(Duration::from_millis(10));
    }
    drop(backend);
    if scenario == Scenario::Subagent {
        verify_restarted_history(&dir, sid, rid)?;
    }
    let store = StateStore::daemon(db.clone());
    let mut state = store.load()?;
    let saved = state
        .sessions
        .iter_mut()
        .find(|s| s.id == sid)
        .context("missing stored task")?;
    store.hydrate(saved)?;
    ensure!(saved.title == "committed title" && saved.messages[1].id == assistant);
    let reader = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let (head,seq,events):(u64,u64,u64) = reader.query_row("SELECT revision,last_committed_seq,(SELECT count(*) FROM session_events WHERE session_id=?1) FROM session_heads WHERE session_id=?1", [sid.to_string()], |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    ensure!(head == revision && seq == events);
    println!("offline durable_revision={head} events={events} submissions={expected_turns}");
    println!(
        "offline reopened_messages={} reopened_status={:?} roles={:?}",
        saved.messages.len(),
        saved.status,
        saved.messages.iter().map(|m| &m.role).collect::<Vec<_>>()
    );
    ensure!(
        saved.status == SessionStatus::Idle,
        "did not persist completed status"
    );
    ensure!(
        saved.messages.len() == expected_turns * 2
            && saved.messages[1].content == "offline-assistant",
        "offline output missing or duplicated"
    );
    Ok(())
}

// A new backend opens the same SQLite database. No connected driver, CLI
// process or in-memory replay window survives the restart.
fn verify_restarted_history(dir: &Path, sid: Uuid, rid: Uuid) -> Result<()> {
    let settings = DaemonSettingsStore::open(dir.join("settings.json"))?;
    let backend = Arc::new(LauncherBackend::new(
        settings,
        StateStore::daemon(dir.join("app.db")),
    )?);
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let token = Uuid::new_v4().to_string();
    let server = {
        let shutdown = shutdown.clone();
        let token = token.clone();
        thread::spawn(move || serve(listener, token, backend, shutdown, ServerOptions::default()))
    };
    let result = (|| -> Result<()> {
        let mut client = Wire::open(addr, &token)?;
        ensure!(matches!(
            client.request(sid, Uuid::nil(), Command::AttachSession)?,
            ResponsePayload::SessionRuntime {
                runtime_id: None,
                ..
            }
        ));
        let ResponsePayload::SubagentHistory {
            entries,
            next_before: None,
        } = client.request(
            sid,
            Uuid::nil(),
            Command::ListSubagents {
                session_id: sid,
                before: None,
            },
        )?
        else {
            bail!("history lookup failed")
        };
        ensure!(entries.len() == 1);
        let entry = &entries[0];
        ensure!(entry.runtime_id == rid && entry.item.key.provider_id == "helper");
        ensure!(!entry.item.can_stop && entry.item.control_id.is_none());
        ensure!(entry.item.status == launcher_protocol::model::BackgroundWorkStatus::Stopped);
        ensure!(entry.item.output.is_none() && !entry.item.output_truncated);
        ensure!(entry.item.origin_activity_id.as_deref() == Some("spawn"));
        let mut output = String::new();
        loop {
            let ResponsePayload::SubagentOutput {
                text,
                next_offset,
                total_bytes,
            } = client.request(
                sid,
                Uuid::nil(),
                Command::ReadSubagentOutput {
                    session_id: sid,
                    id: entry.id,
                    offset: output.len() as u64,
                },
            )?
            else {
                bail!("missing output page")
            };
            ensure!(total_bytes == entry.output_bytes && !text.is_empty());
            output.push_str(&text);
            let Some(next) = next_offset else { break };
            ensure!(next == output.len() as u64 && next < total_bytes);
        }
        ensure!(output.len() as u64 == entry.output_bytes);
        ensure!(output.starts_with(&format!("开头{}末尾", "0".repeat(600_000))));
        ensure!(
            output.contains("pwd")
                && output.contains("found")
                && !output.contains("offline-assistant")
        );
        println!(
            "Recovered {} child bytes without starting a provider",
            output.len()
        );
        client.close()
    })();
    shutdown.store(true, Ordering::Release);
    server
        .join()
        .map_err(|_| anyhow::anyhow!("restarted server panicked"))??;
    result
}
