//! Native DeepSeek Harness driver.
//!
//! `dsh web` is the Harness client API: unary session operations travel over
//! typed HTTP envelopes while ordered session events, projections, approval
//! requests, questions, and background jobs arrive on its downlink streams.
//! Keeping that protocol intact gives Launcher native resume/fork semantics and
//! avoids reverse-engineering the human CLI output.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::thread;

use anyhow::{Context as _, anyhow, bail};
use crossbeam_channel::{Sender, unbounded};
use parking_lot::Mutex;
use serde_json::{Value, json};
use uuid::Uuid;

use super::activity;
use crate::deepseek_pool::PooledDeepSeekServer;
use crate::driver::{
    DriverControl, DriverEventSender, DriverEventSink, DriverStartOptions, SessionOptions,
};
use crate::model::{
    ActivityKind, BackgroundWorkEvent, BackgroundWorkItem, BackgroundWorkKey, BackgroundWorkKind,
    BackgroundWorkStatus, DriverEvent, PermissionOption, ProviderResumeCursor, ReportedCommand,
    RuntimeMode, UserInputAnswer, UserInputOption, UserInputQuestion,
};

enum CommandMessage {
    Prompt(String),
    Steer(String),
    Cancel,
    StopChild(BackgroundWorkKey, String),
    Respond {
        request_id: String,
        option_id: String,
    },
    RespondUserInput {
        request_id: String,
        answers: Vec<UserInputAnswer>,
    },
    ApplyOptions(SessionOptions, Sender<bool>),
    Shutdown,
}

enum PendingInteraction {
    Approval {
        session_id: String,
        rpc_id: String,
        approval_id: String,
    },
    Question {
        session_id: String,
        rpc_id: String,
        questions: Vec<DeepSeekPendingQuestion>,
    },
}

struct DeepSeekPendingQuestion {
    id: String,
    option_labels: HashSet<String>,
}

#[derive(Clone)]
struct ToolCallState {
    name: String,
    title: String,
    kind: ActivityKind,
    arguments: Value,
}

#[derive(Hash, PartialEq, Eq)]
struct OutputBlock {
    turn: u64,
    step: u64,
    index: Option<u64>,
    reasoning: bool,
}

struct StreamState {
    children: HashMap<String, ChildSession>,
    last_seq: i64,
    turn_active: bool,
    command_names: HashSet<String>,
    completed_turn_seqs: Arc<Mutex<Vec<u64>>>,
    streamed_blocks: HashMap<OutputBlock, super::subagent::StreamedText>,
    tools: HashMap<String, ToolCallState>,
    pending: HashMap<String, PendingInteraction>,
}

struct HistorySnapshot {
    events: Vec<Value>,
    projection_values: Option<Value>,
    last_seq: i64,
    turn_active: bool,
    completed_turn_seqs: Vec<u64>,
}

pub struct DeepSeekDriver {
    // As with the other resident transports, Drop releases this lease before
    // waking the worker so final process teardown cannot block the UI thread.
    server: Option<PooledDeepSeekServer>,
    session_id: String,
    cwd: std::path::PathBuf,
    agent_preset: Option<String>,
    commands: Sender<CommandMessage>,
    completed_turn_seqs: Arc<Mutex<Vec<u64>>>,
}

impl DeepSeekDriver {
    pub fn start(options: DriverStartOptions, events: DriverEventSender) -> anyhow::Result<Self> {
        let DriverStartOptions {
            binary,
            cwd,
            mode,
            model,
            reasoning_effort,
            service_tier,
            context_window: _,
            agent_preset,
            computer_use_enabled: _,
            provider_cursor,
        } = options;
        let (requested_session_id, resuming) = match provider_cursor {
            Some(ProviderResumeCursor::DeepSeek { session_id }) if !session_id.is_empty() => {
                (session_id, true)
            }
            Some(cursor) => {
                return Err(anyhow!(
                    "cannot resume DeepSeek Harness from a {} cursor",
                    cursor.provider().display_name()
                ));
            }
            _ => (Uuid::new_v4().to_string(), false),
        };

        let server = crate::deepseek_pool::acquire(&binary)?;
        // Subscribe first. A create immediately publishes host and mux state,
        // and buffering that state closes the create/history race.
        let event_rx = server.subscribe(&requested_session_id);
        let created = server
            .rpc(
                "session.create",
                session_create_payload(
                    &cwd,
                    &requested_session_id,
                    if resuming {
                        None
                    } else {
                        agent_preset.as_deref()
                    },
                ),
            )
            .context("could not open a DeepSeek Harness session")?;
        let session_id = created
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("DeepSeek Harness returned no session ID"))?;
        if session_id != requested_session_id {
            bail!("DeepSeek Harness returned a different session ID than requested");
        }
        let selected_agent_preset = created
            .get("agentPreset")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or(agent_preset);

        let baseline = fetch_projections(&server, &session_id)
            .context("could not read DeepSeek Harness session projections")?;
        normalize_legacy_read_only_mode(&server, &session_id, baseline.as_ref())
            .context("could not normalize the DeepSeek Harness session")?;
        let available_commands = fetch_commands(&server, &session_id)
            .context("could not read DeepSeek Harness commands")?;
        let command_names = available_commands
            .iter()
            .map(|command| command.name.clone())
            .collect::<HashSet<_>>();
        let initial_options = SessionOptions {
            mode,
            model,
            reasoning_effort,
            service_tier,
            context_window: None,
        };
        apply_session_options(&server, &session_id, &initial_options, baseline.as_ref())
            .context("could not configure the DeepSeek Harness session")?;
        // Selecting a model or changing a native command-backed option appends
        // durable state. Take the history cut after those operations so their
        // already-buffered stream frames are deduplicated by sequence.
        let history = fetch_history(&server, &session_id, None)
            .context("could not refresh DeepSeek Harness session history")?;
        let _ = events.send(DriverEvent::Connected {
            provider_cursor: Some(ProviderResumeCursor::DeepSeek {
                session_id: session_id.clone(),
            }),
        });
        let _ = events.send(DriverEvent::AgentPresetSelected(
            selected_agent_preset.clone(),
        ));
        let _ = events.send(DriverEvent::AvailableCommands(available_commands));
        if let Some(values) = history.projection_values.as_ref() {
            emit_projection_values(values, &events);
        }
        if history.turn_active {
            let _ = events.send(DriverEvent::TurnStarted);
        }

        let completed_turn_seqs = Arc::new(Mutex::new(history.completed_turn_seqs));
        let mode = Arc::new(Mutex::new(mode));
        let (commands, command_rx) = unbounded();
        let worker_server = server.clone();
        let worker_session_id = session_id.clone();
        let worker_events = events;
        let worker_mode = Arc::clone(&mode);
        let worker_completed_turn_seqs = Arc::clone(&completed_turn_seqs);
        thread::Builder::new()
            .name("launcher-deepseek-driver".into())
            .spawn(move || {
                let mut state = StreamState {
                    children: HashMap::new(),
                    last_seq: history.last_seq,
                    turn_active: history.turn_active,
                    command_names,
                    completed_turn_seqs: worker_completed_turn_seqs,
                    streamed_blocks: HashMap::new(),
                    tools: HashMap::new(),
                    pending: HashMap::new(),
                };
                if resuming {
                    recover_children(
                        &worker_server,
                        &worker_session_id,
                        &worker_events,
                        &mut state,
                    );
                }
                loop {
                    crossbeam_channel::select! {
                        recv(command_rx) -> message => {
                            let Ok(message) = message else { return; };
                            if !handle_command(
                                message,
                                &worker_server,
                                &worker_session_id,
                                &worker_events,
                                &worker_mode,
                                &mut state,
                            ) {
                                return;
                            }
                        }
                        recv(event_rx) -> envelope => {
                            let Ok(envelope) = envelope else { return; };
                            if !handle_envelope(
                                &envelope,
                                &worker_server,
                                &worker_session_id,
                                &worker_events,
                                &worker_mode,
                                &mut state,
                            ) {
                                return;
                            }
                        }
                    }
                }
            })?;

        Ok(Self {
            server: Some(server),
            session_id,
            cwd,
            agent_preset: selected_agent_preset,
            commands,
            completed_turn_seqs,
        })
    }
}

impl DriverControl for DeepSeekDriver {
    fn prompt(&self, prompt: String) {
        let _ = self.commands.send(CommandMessage::Prompt(prompt));
    }

    fn supports_steer(&self) -> bool {
        true
    }

    fn steer(&self, prompt: String) {
        let _ = self.commands.send(CommandMessage::Steer(prompt));
    }

    fn cancel(&self) {
        let _ = self.commands.send(CommandMessage::Cancel);
    }

    fn stop_background_work(&self, key: BackgroundWorkKey, control_id: String) {
        let _ = self
            .commands
            .send(CommandMessage::StopChild(key, control_id));
    }

    fn respond(&self, request_id: String, option_id: String) {
        let _ = self.commands.send(CommandMessage::Respond {
            request_id,
            option_id,
        });
    }

    fn respond_user_input(&self, request_id: String, answers: Vec<UserInputAnswer>) {
        let _ = self.commands.send(CommandMessage::RespondUserInput {
            request_id,
            answers,
        });
    }

    fn apply_options(&self, options: SessionOptions) -> bool {
        // Effort rides on selectModel. Never acknowledge a change that
        // skips the only RPC capable of applying it.
        if options.model.is_none() && options.reasoning_effort.is_some() {
            return false;
        }
        let (ack, result) = crossbeam_channel::bounded(1);
        self.commands
            .send(CommandMessage::ApplyOptions(options, ack))
            .is_ok()
            && result
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap_or(false)
    }

    fn fork(&self, turns_to_remove: usize) -> anyhow::Result<ProviderResumeCursor> {
        let server = self
            .server
            .as_deref()
            .ok_or_else(|| anyhow!("DeepSeek Harness driver is shutting down"))?;
        let turns = self.completed_turn_seqs.lock();
        let retained = turns.len().checked_sub(turns_to_remove).ok_or_else(|| {
            anyhow!(
                "cannot remove {turns_to_remove} turns from a {}-turn DeepSeek Harness session",
                turns.len()
            )
        })?;
        let session_id = if retained == 0 {
            let session_id = Uuid::new_v4().to_string();
            let created = server.rpc(
                "session.create",
                session_create_payload(&self.cwd, &session_id, self.agent_preset.as_deref()),
            )?;
            created
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| anyhow!("DeepSeek Harness returned no fork session ID"))?
        } else {
            let forked = server.rpc(
                "session.fork",
                json!({
                    "sessionId": self.session_id,
                    "atSeq": turns[retained - 1],
                }),
            )?;
            forked
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| anyhow!("DeepSeek Harness returned no fork session ID"))?
        };
        Ok(ProviderResumeCursor::DeepSeek { session_id })
    }
}

impl Drop for DeepSeekDriver {
    fn drop(&mut self) {
        drop(self.server.take());
        let _ = self.commands.send(CommandMessage::Shutdown);
    }
}

fn session_create_payload(
    cwd: &std::path::Path,
    session_id: &str,
    agent_preset: Option<&str>,
) -> Value {
    let mut payload = json!({
        "cwd": cwd.to_string_lossy(),
        "sessionId": session_id,
    });
    if let Some(agent_preset) = agent_preset {
        payload["agentPreset"] = Value::String(agent_preset.to_owned());
    }
    payload
}

fn handle_command(
    message: CommandMessage,
    server: &PooledDeepSeekServer,
    session_id: &str,
    events: &impl DriverEventSink,
    mode: &Mutex<RuntimeMode>,
    state: &mut StreamState,
) -> bool {
    match message {
        CommandMessage::Prompt(text) => {
            if !state.turn_active {
                state.turn_active = true;
                let _ = events.send(DriverEvent::TurnStarted);
            }
            if harness_command_name(&text).is_some_and(|name| state.command_names.contains(name)) {
                match execute_harness_command(server, session_id, &text) {
                    Ok(execution) => {
                        let summary = execution.text.or_else(|| {
                            execution
                                .success
                                .then(|| "DeepSeek Harness command completed".to_owned())
                        });
                        state.turn_active = false;
                        let _ = events.send(DriverEvent::TurnFinished {
                            success: execution.success,
                            summary,
                        });
                    }
                    Err(error) => {
                        state.turn_active = false;
                        let _ = events.send(DriverEvent::TurnFinished {
                            success: false,
                            summary: Some(format!(
                                "DeepSeek Harness rejected the command: {error}"
                            )),
                        });
                    }
                }
                return true;
            }
            match prompt(server, session_id, &text, "queue") {
                Ok(_) => {}
                Err(error) => {
                    state.turn_active = false;
                    let _ = events.send(DriverEvent::Error(format!(
                        "DeepSeek Harness rejected the prompt: {error}"
                    )));
                    let _ = events.send(DriverEvent::TurnFinished {
                        success: false,
                        summary: Some("DeepSeek Harness could not start the turn".into()),
                    });
                }
            }
        }
        CommandMessage::Steer(text) => match prompt(server, session_id, &text, "steer") {
            Ok(_) => {
                let _ = events.send(DriverEvent::SteerAccepted { message: text });
            }
            Err(error) => {
                let reason = error.to_string();
                let event = if error.is::<crate::deepseek_session::RpcRejected>() {
                    DriverEvent::SteerRejected {
                        message: text,
                        reason,
                    }
                } else {
                    DriverEvent::SteerUnconfirmed {
                        message: text,
                        reason,
                    }
                };
                let _ = events.send(event);
            }
        },
        CommandMessage::Cancel => {
            if let Err(error) = server.rpc("session.cancel", json!({"sessionId": session_id})) {
                let _ = events.send(DriverEvent::Error(format!(
                    "DeepSeek Harness could not cancel the turn: {error}"
                )));
            }
        }
        CommandMessage::StopChild(key, id) => {
            let Some((child, payload)) = state.children.get_mut(&id).and_then(|child| {
                if !server.owns_child(session_id, &id) {
                    return None;
                }
                let payload = child.interrupt_request(session_id, &key, &id)?;
                Some((child, payload))
            }) else {
                super::subagent::stop_failed(events, key, id, tr!("background.stop_not_running"));
                return true;
            };
            // Unlike session.cancel this RPC checks the durable parent-child
            // relationship. Only a continuable child accepts it.
            let result = server.rpc("subagent.interrupt", payload);
            match result {
                Ok(value) if value.get("accepted") == Some(&Value::Bool(true)) => {
                    child.update(BackgroundWorkStatus::Stopping, events);
                }
                result => {
                    let message = result
                        .err()
                        .map(|error| error.to_string())
                        .unwrap_or_else(|| tr!("background.stop_not_running"));
                    super::subagent::stop_failed(events, key, id, message);
                }
            }
        }
        CommandMessage::Respond {
            request_id,
            option_id,
        } => {
            let Some(pending) = state.pending.remove(&request_id) else {
                return true;
            };
            let owner = match &pending {
                PendingInteraction::Approval { session_id, .. }
                | PendingInteraction::Question { session_id, .. } => session_id,
            };
            if owner != session_id && !server.owns_child(session_id, owner) {
                return true;
            }
            let response = match pending {
                PendingInteraction::Approval {
                    rpc_id,
                    approval_id,
                    session_id,
                } => server.respond(
                    &rpc_id,
                    json!({
                        "sessionId": session_id,
                        "approvalId": approval_id,
                        "outcome": if option_id == "allow" { "allowed-once" } else { "rejected" },
                    }),
                ),
                PendingInteraction::Question { rpc_id, .. } => server.reject_response(
                    &rpc_id,
                    "a structured question requires a structured answer",
                ),
            };
            if let Err(error) = response {
                let _ = events.send(DriverEvent::Error(format!(
                    "DeepSeek Harness rejected the interaction response: {error}"
                )));
            }
        }
        CommandMessage::RespondUserInput {
            request_id,
            answers,
        } => {
            let Some(PendingInteraction::Question {
                rpc_id,
                questions,
                session_id: owner,
            }) = state.pending.remove(&request_id)
            else {
                return true;
            };
            if owner != session_id && !server.owns_child(session_id, &owner) {
                return true;
            }
            let answers = deepseek_question_answers(&questions, &answers);
            if let Err(error) = server.respond(
                &rpc_id,
                json!({
                    "sessionId": owner,
                    "answer": {"answers": answers}
                }),
            ) {
                let _ = events.send(DriverEvent::Error(format!(
                    "DeepSeek Harness rejected the question response: {error}"
                )));
            }
        }
        CommandMessage::ApplyOptions(options, ack) => {
            let projections = fetch_projections(server, session_id).ok().flatten();
            let applied =
                apply_session_options(server, session_id, &options, projections.as_ref()).is_ok();
            if applied {
                *mode.lock() = options.mode;
            }
            let _ = ack.send(applied);
        }
        CommandMessage::Shutdown => return false,
    }
    true
}

fn deepseek_question_answers(
    questions: &[DeepSeekPendingQuestion],
    answers: &[UserInputAnswer],
) -> Vec<Value> {
    questions
        .iter()
        .map(|question| {
            let submitted = answers
                .iter()
                .find(|answer| answer.question_id == question.id)
                .map(|answer| answer.answers.as_slice())
                .unwrap_or_default();
            let selected = submitted
                .iter()
                .filter(|answer| question.option_labels.contains(answer.as_str()))
                .cloned()
                .collect::<Vec<_>>();
            let custom = submitted
                .iter()
                .filter(|answer| !question.option_labels.contains(answer.as_str()))
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let mut answer = json!({"id": question.id, "selected": selected});
            if !custom.is_empty() {
                answer["custom"] = Value::String(custom);
            }
            answer
        })
        .collect()
}

/// Harness has two separate registries: jobs and session-backed children.
/// A job id is never a child-session interrupt handle.
struct ChildSession {
    item: BackgroundWorkItem,
    mode: Option<String>,
    last_seq: Option<u64>,
    streamed: HashMap<(u64, u64), super::subagent::StreamedText>,
}

impl ChildSession {
    fn new(id: &str, parent: &str) -> Self {
        let mut item = super::subagent::new(id, None, None, BackgroundWorkStatus::Starting);
        item.parent_id = Some(parent.to_owned());
        item.background = true;
        Self {
            item,
            mode: None,
            last_seq: None,
            streamed: HashMap::new(),
        }
    }

    fn describe(&mut self, value: &Value) {
        if let Some(mode @ ("continuable" | "one-shot")) = value.get("mode").and_then(Value::as_str)
        {
            self.mode = Some(mode.to_owned());
            self.item.control_id =
                (mode == "continuable").then(|| self.item.key.provider_id.clone());
        }
        if let Some(label) = value
            .get("label")
            .and_then(Value::as_str)
            .filter(|label| !label.is_empty())
        {
            self.item.title = label.to_owned();
        }
        if let Some(model) = value.get("agentModel").and_then(Value::as_str) {
            self.item.model = Some(model.to_owned());
        }
    }

    fn update(&mut self, status: BackgroundWorkStatus, events: &impl DriverEventSink) {
        self.item.status = status;
        self.item.can_stop =
            status == BackgroundWorkStatus::Running && self.item.control_id.is_some();
        if !status.is_live() {
            self.streamed.clear();
        }
        super::subagent::publish(events, self.item.clone());
    }

    fn output(&self, delta: &str, events: &impl DriverEventSink) {
        super::subagent::append(events, &self.item.key.provider_id, delta);
    }

    fn interrupt_request(&self, root: &str, key: &BackgroundWorkKey, id: &str) -> Option<Value> {
        if id == root
            || &self.item.key != key
            || !self.item.can_stop
            || self.item.control_id.as_deref() != Some(id)
            || self.mode.as_deref() != Some("continuable")
        {
            return None;
        }
        Some(json!({
            "parentSessionId": self.item.parent_id.as_deref()?,
            "childSessionId": id,
            "mode": "continuable",
        }))
    }

    fn event(&mut self, event: &Value, events: &impl DriverEventSink) {
        let Some(seq) = event.get("seq").and_then(Value::as_u64) else {
            return;
        };
        if self.last_seq.is_some_and(|last| seq <= last) {
            return;
        }
        self.last_seq = Some(seq);
        let data = &event["data"];
        let step = (
            data["turn"].as_u64().unwrap_or(0),
            data["step"].as_u64().unwrap_or(0),
        );
        match event["type"].as_str() {
            Some("subagent/descriptor") => {
                // The descriptor also contains private configuration. Extract
                // only the public label, model name and control capability.
                self.describe(data);
                self.update(self.item.status, events);
            }
            Some("user/message") if data["source"]["kind"] == "user" => {
                if let Some(prompt) = crate::deepseek_session::visible_text(&data["content"]) {
                    self.item.command = Some(prompt);
                    self.update(self.item.status, events);
                }
            }
            Some("turn/start") => self.update(BackgroundWorkStatus::Running, events),
            Some("turn/end") => {
                let reason = data.pointer("/reason/kind").and_then(Value::as_str);
                let status = match reason {
                    Some("completed" | "max-tokens") => BackgroundWorkStatus::Completed,
                    Some("aborted" | "interrupted") => BackgroundWorkStatus::Stopped,
                    _ => BackgroundWorkStatus::Failed,
                };
                self.item.detail = turn_end_summary(data, reason);
                self.update(status, events);
            }
            Some("tool/call") => {
                if let Some(name) = data["name"].as_str() {
                    self.output(&format!("› {name}\n"), events);
                }
            }
            Some("tool/result") => {
                for block in data["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool-result" {
                        super::subagent::append_result(
                            events,
                            &self.item.key.provider_id,
                            &block["content"],
                        );
                    }
                }
            }
            Some("assistant/chunk") if data["chunk"]["type"] == "text-delta" => {
                if let Some(delta) = data["chunk"]["text"].as_str() {
                    self.streamed.entry(step).or_default().push(delta);
                    self.output(delta, events);
                }
            }
            Some("assistant/message") => {
                let text = data["message"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|block| block["type"] == "text")
                    .filter_map(|block| block["text"].as_str())
                    .collect::<String>();
                let streamed = self.streamed.remove(&step);
                if !text.is_empty() || streamed.is_some() {
                    let suffix = streamed
                        .unwrap_or_default()
                        .missing_suffix(&text)
                        .unwrap_or(&text);
                    self.output(&format!("{suffix}\n\n"), events);
                }
            }
            _ => {}
        }
    }
}

fn recover_children(
    server: &PooledDeepSeekServer,
    parent: &str,
    events: &impl DriverEventSink,
    state: &mut StreamState,
) {
    let Ok(list) = server.rpc("subagent.list", json!({"parentSessionId": parent})) else {
        return;
    };
    for entry in list["entries"].as_array().into_iter().flatten() {
        if entry["kind"] != "child" || entry["activity"] != "running" {
            continue;
        }
        let Some(id) = entry["id"]
            .as_str()
            .filter(|id| *id != parent && !id.is_empty())
        else {
            continue;
        };
        server.attach_child(parent, id);
        if !server.owns_child(parent, id) {
            continue;
        }
        let child = state
            .children
            .entry(id.to_owned())
            .or_insert_with(|| ChildSession::new(id, parent));
        child.describe(entry);
        child.update(BackgroundWorkStatus::Running, events);
    }
}

fn withdraw_interactions(
    state: &mut StreamState,
    owner: &str,
    payload: &Value,
    events: &impl DriverEventSink,
) {
    state.pending.retain(|request_id, pending| {
        let removed = payload["type"] == "host/session-removed";
        let resolved = match pending {
            PendingInteraction::Approval {
                session_id,
                approval_id,
                ..
            } => {
                session_id == owner
                    && (removed
                        || (payload["type"] == "approval/resolved"
                            && payload["approvalId"] == approval_id.as_str()))
            }
            PendingInteraction::Question { session_id, .. } => {
                session_id == owner
                    && (removed
                        || (payload["type"] == "question/resolved"
                            && payload["questionRpcId"] == request_id.as_str()))
            }
        };
        if resolved {
            let _ = events.send(DriverEvent::RequestResolved {
                request_id: request_id.clone(),
            });
        }
        !resolved
    });
}

fn handle_envelope(
    envelope: &Value,
    server: &PooledDeepSeekServer,
    session_id: &str,
    events: &impl DriverEventSink,
    mode: &Mutex<RuntimeMode>,
    state: &mut StreamState,
) -> bool {
    let payload = envelope.get("payload").unwrap_or(envelope);
    let kind = payload.get("type").and_then(Value::as_str);
    let owner = payload
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or(session_id);
    if owner != session_id
        && matches!(
            kind,
            Some(
                "approval/requested"
                    | "approval/resolved"
                    | "question/requested"
                    | "question/resolved"
            )
        )
    {
        // A question from a known child still needs a visible card. Keep
        // the original scope all the way through the human's reply.
        if !state.children.contains_key(owner) || !server.owns_child(session_id, owner) {
            return true;
        }
    } else if owner != session_id {
        if kind == Some("host/session-added")
            && payload["origin"] == "subagent"
            && let Some(parent) = payload["parentSessionId"].as_str()
            && (parent == session_id || state.children.contains_key(parent))
        {
            let child = state
                .children
                .entry(owner.to_owned())
                .or_insert_with(|| ChildSession::new(owner, parent));
            child.item.role = payload["agentPreset"].as_str().map(str::to_owned);
            child.item.cwd = payload["cwd"].as_str().map(str::to_owned);
            child.update(child.item.status, events);
        }
        let Some(child) = state.children.get_mut(owner) else {
            return true;
        };
        match kind {
            Some("session/event") => child.event(&payload["event"], events),
            Some("session/projection") if payload["key"] == "subagent" => {
                if payload["value"].is_null() {
                    child.mode = None;
                    child.item.control_id = None;
                }
                child.describe(&payload["value"]);
                child.update(child.item.status, events);
            }
            Some("host/session-status")
                if payload["running"] == true
                    && child.item.status == BackgroundWorkStatus::Starting =>
            {
                child.update(BackgroundWorkStatus::Running, events);
            }
            Some("host/agent-error") => {
                child.item.detail = payload["message"].as_str().map(str::to_owned);
                child.update(BackgroundWorkStatus::Failed, events);
            }
            Some("host/session-removed") => {
                if child.item.status.is_live() {
                    child.update(BackgroundWorkStatus::Lost, events);
                }
                state.children.remove(owner);
                withdraw_interactions(state, owner, payload, events);
            }
            Some("session/subscribed")
                if payload["lastSeq"]
                    .as_u64()
                    .is_some_and(|seq| child.last_seq.is_none_or(|seen| seq > seen))
                    && let Some(mode) = child.mode.as_ref()
                    && let Ok(history) = server.rpc(
                        "subagent.history",
                        json!({
                            "parentSessionId": child.item.parent_id, "childSessionId": owner,
                            "mode": mode, "maxMessages": 20,
                        }),
                    ) =>
            {
                for entry in history["events"].as_array().into_iter().flatten() {
                    child.event(&entry["event"], events);
                }
            }
            _ => return true,
        }
        return true;
    }
    match kind {
        Some("session/event") => {
            if let Some(event) = payload.get("event") {
                handle_session_event(event, payload.get("view"), events, state);
            }
        }
        Some("session/subscribed") => {
            let remote_last_seq = payload.get("lastSeq").and_then(Value::as_i64).unwrap_or(-1);
            if remote_last_seq > state.last_seq {
                match fetch_history(server, session_id, Some(state.last_seq)) {
                    Ok(history) => {
                        for entry in history.events {
                            let event = entry.get("event").unwrap_or(&entry);
                            let view = entry.get("view");
                            handle_session_event(event, view, events, state);
                        }
                        if let Some(values) = history.projection_values.as_ref() {
                            emit_projection_values(values, events);
                        }
                    }
                    Err(error) => {
                        let _ = events.send(DriverEvent::Error(format!(
                            "DeepSeek Harness could not recover its event stream: {error}"
                        )));
                    }
                }
            }
        }
        Some("approval/requested") => {
            handle_approval_request(envelope, payload, server, owner, events, mode, state);
        }
        Some("question/requested") => {
            handle_question_request(envelope, payload, server, owner, events, state);
        }
        Some("approval/resolved" | "question/resolved") => {
            withdraw_interactions(state, owner, payload, events);
        }
        Some("session/jobs") => emit_jobs(payload, events, state),
        Some("session/projection") => {
            if let (Some(key), Some(value)) = (
                payload.get("key").and_then(Value::as_str),
                payload.get("value"),
            ) {
                emit_projection(key, value, events);
            }
        }
        Some("host/remote-event")
            if payload.get("event").and_then(Value::as_str) == Some("commands/change") =>
        {
            match fetch_commands(server, session_id) {
                Ok(commands) => {
                    state.command_names = commands
                        .iter()
                        .map(|command| command.name.clone())
                        .collect();
                    let _ = events.send(DriverEvent::AvailableCommands(commands));
                }
                Err(error) => {
                    let _ = events.send(DriverEvent::Error(format!(
                        "DeepSeek Harness could not refresh its commands: {error}"
                    )));
                }
            }
        }
        Some("host/agent-error") => {
            let message = payload
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("DeepSeek Harness agent failed");
            let _ = events.send(DriverEvent::Error(message.to_owned()));
        }
        Some("stream/error") => {
            let message = payload
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("DeepSeek Harness event stream failed");
            let _ = events.send(DriverEvent::Error(message.to_owned()));
        }
        Some("launcher/process-exited") => {
            let message = payload
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("DeepSeek Harness exited");
            let _ = events.send(DriverEvent::Error(message.to_owned()));
            let _ = events.send(DriverEvent::ProcessExited);
            return false;
        }
        _ => {}
    }
    true
}

fn handle_session_event(
    event: &Value,
    view: Option<&Value>,
    events: &impl DriverEventSink,
    state: &mut StreamState,
) {
    let Some(seq) = event.get("seq").and_then(Value::as_u64) else {
        return;
    };
    if i64::try_from(seq).is_ok_and(|seq| seq <= state.last_seq) {
        return;
    }
    state.last_seq = i64::try_from(seq).unwrap_or(i64::MAX);
    let data = event.get("data").unwrap_or(&Value::Null);
    match event.get("type").and_then(Value::as_str) {
        Some("turn/start") => {
            if !state.turn_active {
                state.turn_active = true;
                let _ = events.send(DriverEvent::TurnStarted);
            }
        }
        Some("turn/end") => {
            state.streamed_blocks.clear();
            let mut turns = state.completed_turn_seqs.lock();
            if turns.last().copied() != Some(seq) {
                turns.push(seq);
            }
            drop(turns);
            let reason = data.pointer("/reason/kind").and_then(Value::as_str);
            let success = matches!(reason, Some("completed" | "max-tokens"));
            let summary = turn_end_summary(data, reason);
            if !success && let Some(summary) = summary.as_ref() {
                let _ = events.send(DriverEvent::Error(summary.clone()));
            }
            if state.turn_active {
                state.turn_active = false;
                let _ = events.send(DriverEvent::TurnFinished { success, summary });
            }
        }
        Some("assistant/chunk") => {
            let chunk = data.get("chunk").unwrap_or(&Value::Null);
            let turn = data.get("turn").and_then(Value::as_u64).unwrap_or(0);
            let step = data.get("step").and_then(Value::as_u64).unwrap_or(0);
            match chunk.get("type").and_then(Value::as_str) {
                Some(kind @ ("text-delta" | "reasoning-delta")) => {
                    if let Some(text) = chunk["text"].as_str().filter(|s| !s.is_empty()) {
                        let reasoning = kind == "reasoning-delta";
                        let block = OutputBlock {
                            turn,
                            step,
                            index: chunk["index"].as_u64(),
                            reasoning,
                        };
                        state.streamed_blocks.entry(block).or_default().push(text);
                        let _ = events.send(if reasoning {
                            DriverEvent::ReasoningDelta(text.to_owned())
                        } else {
                            DriverEvent::TextDelta(text.to_owned())
                        });
                    }
                }
                Some("usage") => emit_usage(chunk.get("usage"), events),
                _ => {}
            }
        }
        Some("assistant/message") => {
            let turn = data.get("turn").and_then(Value::as_u64).unwrap_or(0);
            let step = data.get("step").and_then(Value::as_u64).unwrap_or(0);
            // A step can mix reasoning, tools and text. A single received
            // delta does not prove the whole step arrived before reconnect.
            for (index, block) in data["message"]["content"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                let reasoning = match block["type"].as_str() {
                    Some("reasoning") => true,
                    Some("text") => false,
                    _ => continue,
                };
                let Some(text) = block["text"].as_str() else {
                    continue;
                };
                let mut key = OutputBlock {
                    turn,
                    step,
                    index: Some(index as u64),
                    reasoning,
                };
                let streamed = state.streamed_blocks.remove(&key).or_else(|| {
                    key.index = None;
                    state.streamed_blocks.remove(&key)
                });
                let suffix = match streamed {
                    Some(prefix) => prefix.missing_suffix(text).unwrap_or_default(),
                    None => text,
                };
                if !suffix.is_empty() {
                    let _ = events.send(if reasoning {
                        DriverEvent::ReasoningDelta(suffix.to_owned())
                    } else {
                        DriverEvent::TextDelta(suffix.to_owned())
                    });
                }
            }
            emit_usage(data.get("usage"), events);
        }
        Some("tool/call") => handle_tool_call(data, view, events, state),
        Some("tool/result") => handle_tool_result(data, view, events, state),
        Some("todo/write") => {
            let todos = data.get("todos").cloned().unwrap_or_else(|| json!([]));
            let item = activity::tool_activity(
                Some(format!("deepseek-todo-{seq}")),
                ActivityKind::Plan,
                "Plan updated".into(),
                None,
                Some(&todos),
                None,
                false,
                true,
            );
            let _ = events.send(DriverEvent::RichActivity(item));
        }
        Some("request/context") => {
            let window = data
                .get("contextWindow")
                .and_then(Value::as_u64)
                .filter(|window| *window > 0);
            if window.is_some() {
                let _ = events.send(DriverEvent::UsageUpdated {
                    context_tokens: None,
                    context_window: window,
                });
            }
        }
        Some("session/title") => {
            let title = data
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_owned);
            let _ = events.send(DriverEvent::AutoTitleUpdated(title));
        }
        _ => {}
    }
}

fn handle_tool_call(
    data: &Value,
    view: Option<&Value>,
    events: &impl DriverEventSink,
    state: &mut StreamState,
) {
    let Some(call_id) = data
        .get("callId")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    let name = data
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_owned();
    let arguments = data
        .get("arguments")
        .and_then(Value::as_str)
        .and_then(|arguments| serde_json::from_str(arguments).ok())
        .unwrap_or_else(|| data.get("arguments").cloned().unwrap_or(Value::Null));
    let presented = view.and_then(|view| view.get("view"));
    let title = presented
        .and_then(|view| view.get("title"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| activity::input_title(Some(&arguments)))
        .unwrap_or_else(|| name.clone());
    let kind = presented
        .and_then(presented_activity_kind)
        .unwrap_or_else(|| super::support::classify_tool(&name));
    state.tools.insert(
        call_id.clone(),
        ToolCallState {
            name,
            title: title.clone(),
            kind,
            arguments: arguments.clone(),
        },
    );
    let item = activity::tool_activity(
        Some(call_id),
        kind,
        title,
        Some(&arguments),
        None,
        presented,
        false,
        false,
    )
    .with_tool_name(data.get("name").and_then(Value::as_str));
    let _ = events.send(DriverEvent::RichActivity(item));
}

fn handle_tool_result(
    data: &Value,
    view: Option<&Value>,
    events: &impl DriverEventSink,
    state: &mut StreamState,
) {
    let call_id = data
        .pointer("/message/source/callId")
        .or_else(|| data.pointer("/message/content/0/toolCallId"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let stored = call_id
        .as_ref()
        .and_then(|call_id| state.tools.remove(call_id));
    let presented = view.and_then(|view| view.get("view"));
    let name = stored
        .as_ref()
        .map(|tool| tool.name.as_str())
        .unwrap_or("tool");
    let kind = stored
        .as_ref()
        .map(|tool| tool.kind)
        .or_else(|| presented.and_then(presented_activity_kind))
        .unwrap_or_else(|| super::support::classify_tool(name));
    let title = presented
        .and_then(|view| view.get("title"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| stored.as_ref().map(|tool| tool.title.clone()))
        .unwrap_or_else(|| name.to_owned());
    let arguments = stored.as_ref().map(|tool| &tool.arguments);
    let output = data.pointer("/message/content");
    let failed = data.get("error").is_some_and(|error| !error.is_null())
        || data
            .pointer("/message/content/0/isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let item = activity::tool_activity(
        call_id, kind, title, arguments, output, presented, failed, true,
    )
    .with_tool_name(stored.as_ref().map(|tool| tool.name.as_str()));
    let _ = events.send(DriverEvent::RichActivity(item));
}

fn presented_activity_kind(view: &Value) -> Option<ActivityKind> {
    match view.get("card").and_then(Value::as_str) {
        Some("terminal") => Some(ActivityKind::Command),
        Some("diff") => Some(ActivityKind::FileChange),
        Some("generic") => match view.get("kind").and_then(Value::as_str) {
            Some("read") => Some(ActivityKind::FileRead),
            Some("edit" | "delete" | "move") => Some(ActivityKind::FileChange),
            Some("search") => Some(ActivityKind::FileSearch),
            Some("execute") => Some(ActivityKind::Command),
            Some("fetch") => Some(ActivityKind::Search),
            _ => Some(ActivityKind::Tool),
        },
        Some("search" | "search-matches" | "search-paths") => Some(ActivityKind::FileSearch),
        Some("read") => Some(ActivityKind::FileRead),
        Some("web" | "web-search" | "web-fetch") => Some(ActivityKind::Search),
        _ => None,
    }
}

fn auto_approve(mode: RuntimeMode, payload: &Value) -> bool {
    // The native file tools are named edit/write. apply_patch also supports
    // moves and deletes, so it needs review along with shell and MCP calls.
    mode == RuntimeMode::FullAccess
        || (mode == RuntimeMode::AutoAcceptEdits
            && matches!(
                payload.get("toolName").and_then(Value::as_str),
                Some("edit" | "write")
            ))
}

fn handle_approval_request(
    envelope: &Value,
    payload: &Value,
    server: &PooledDeepSeekServer,
    session_id: &str,
    events: &impl DriverEventSink,
    mode: &Mutex<RuntimeMode>,
    state: &mut StreamState,
) {
    let Some(rpc_id) = envelope.get("rpcId").and_then(Value::as_str) else {
        return;
    };
    if rpc_id.is_empty() || state.pending.contains_key(rpc_id) {
        return;
    }
    let Some(approval_id) = payload.get("approvalId").and_then(Value::as_str) else {
        return;
    };
    if auto_approve(*mode.lock(), payload) {
        if let Err(error) = server.respond(
            rpc_id,
            json!({
                "sessionId": session_id,
                "approvalId": approval_id,
                "outcome": "allowed-once",
            }),
        ) {
            let _ = events.send(DriverEvent::Error(format!(
                "DeepSeek Harness rejected an automatic approval: {error}"
            )));
        }
        return;
    }

    state.pending.insert(
        rpc_id.to_owned(),
        PendingInteraction::Approval {
            session_id: session_id.to_owned(),
            rpc_id: rpc_id.to_owned(),
            approval_id: approval_id.to_owned(),
        },
    );
    let tool_name = payload
        .get("toolName")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let reason = payload
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("DeepSeek Harness is asking for permission to continue");
    let _ = events.send(DriverEvent::Permission {
        request_id: rpc_id.to_owned(),
        title: format!("Allow {tool_name}?"),
        detail: reason.to_owned(),
        options: vec![
            PermissionOption {
                id: "allow".into(),
                label: tr!("permission.allow_once"),
                allow: true,
            },
            PermissionOption {
                id: "reject".into(),
                label: tr!("common.deny"),
                allow: false,
            },
        ],
    });
}

fn handle_question_request(
    envelope: &Value,
    payload: &Value,
    server: &PooledDeepSeekServer,
    session_id: &str,
    events: &impl DriverEventSink,
    state: &mut StreamState,
) {
    let Some(rpc_id) = envelope.get("rpcId").and_then(Value::as_str) else {
        return;
    };
    if rpc_id.is_empty() || state.pending.contains_key(rpc_id) {
        return;
    }
    let Some(questions) = payload.get("questions").and_then(Value::as_array) else {
        return;
    };
    let mut pending_questions = Vec::new();
    let visible_questions = questions
        .iter()
        .enumerate()
        .filter_map(|(index, question)| {
            let text = question
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            if text.is_empty() {
                return None;
            }
            let id = question
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("question-{index}"));
            let options = question
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|option| {
                    let label = option.get("label").and_then(Value::as_str)?.trim();
                    (!label.is_empty()).then(|| UserInputOption {
                        label: label.to_owned(),
                        description: option
                            .get("description")
                            .or_else(|| option.get("detail"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|description| !description.is_empty())
                            .map(str::to_owned),
                    })
                })
                .collect::<Vec<_>>();
            pending_questions.push(DeepSeekPendingQuestion {
                id: id.clone(),
                option_labels: options.iter().map(|option| option.label.clone()).collect(),
            });
            let detail = question
                .get("detail")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|detail| !detail.is_empty());
            Some(UserInputQuestion {
                id,
                header: question
                    .get("header")
                    .and_then(Value::as_str)
                    .filter(|header| !header.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("Question {}", index + 1)),
                question: detail
                    .map(|detail| format!("{text}\n\n{detail}"))
                    .unwrap_or_else(|| text.to_owned()),
                options,
                multi_select: question
                    .get("multiSelect")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect::<Vec<_>>();
    if visible_questions.is_empty() {
        let _ = server.reject_response(rpc_id, "the question request contained no questions");
        return;
    }
    state.pending.insert(
        rpc_id.to_owned(),
        PendingInteraction::Question {
            session_id: session_id.to_owned(),
            rpc_id: rpc_id.to_owned(),
            questions: pending_questions,
        },
    );
    let _ = events.send(DriverEvent::UserInputRequested {
        request_id: rpc_id.to_owned(),
        questions: visible_questions,
    });
}

fn emit_jobs(payload: &Value, events: &impl DriverEventSink, state: &StreamState) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let items = payload
        .get("jobs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|job| {
            let id = job.get("id").and_then(Value::as_str)?;
            let provider_kind = job.get("kind").and_then(Value::as_str).unwrap_or("process");
            let kind = if provider_kind.contains("subagent") {
                BackgroundWorkKind::Subagent
            } else if provider_kind.contains("monitor") {
                BackgroundWorkKind::Monitor
            } else {
                BackgroundWorkKind::Process
            };
            let status = match job.get("status").and_then(Value::as_str) {
                Some("stopping") => BackgroundWorkStatus::Stopping,
                Some("completed") => BackgroundWorkStatus::Completed,
                Some("killed") => BackgroundWorkStatus::Stopped,
                Some("failed") => BackgroundWorkStatus::Failed,
                _ => BackgroundWorkStatus::Running,
            };
            let label = job
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or(provider_kind);
            let mut item = BackgroundWorkItem::new(kind, id, label, status);
            item.detail = job.get("detail").and_then(Value::as_str).map(str::to_owned);
            item.started_at_ms = job.get("startedAt").and_then(Value::as_u64).unwrap_or(now);
            let finished_at = job.get("finishedAt").and_then(Value::as_u64);
            item.updated_at_ms = finished_at.unwrap_or(now);
            item.duration_ms =
                finished_at.map(|finished| finished.saturating_sub(item.started_at_ms));
            item.command = matches!(provider_kind, "bash" | "pwsh").then(|| label.to_owned());
            if kind == BackgroundWorkKind::Subagent {
                item.parent_id = payload["sessionId"].as_str().map(str::to_owned);
            }
            item.background = true;
            // rc.6 exposes no general job-stop RPC. Do not pretend a UI stop
            // button can control work the Host has not made controllable.
            item.can_stop = false;
            Some(item)
        })
        // The job roster does not include continuable child sessions. Keep
        // their registrations alive when a shell changes state.
        .chain(
            state
                .children
                .values()
                .filter(|child| child.item.status.is_live())
                .map(|child| child.item.clone()),
        )
        .collect();
    let _ = events.send(DriverEvent::BackgroundWork(
        BackgroundWorkEvent::ReconcileLive { items },
    ));
}

fn emit_projection_values(values: &Value, events: &impl DriverEventSink) {
    let Some(values) = values.as_object() else {
        return;
    };
    for (key, value) in values {
        emit_projection(key, value, events);
    }
}

fn emit_projection(key: &str, value: &Value, events: &impl DriverEventSink) {
    match key {
        "title" => {
            let title = value
                .as_str()
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_owned);
            let _ = events.send(DriverEvent::AutoTitleUpdated(title));
        }
        "contextPressure" => {
            let tokens = value
                .get("projectedTokens")
                .or_else(|| value.get("pressureTokens"))
                .and_then(Value::as_u64);
            let window = value.get("contextWindow").and_then(Value::as_u64);
            if tokens.is_some() || window.is_some() {
                let _ = events.send(DriverEvent::UsageUpdated {
                    context_tokens: tokens,
                    context_window: window,
                });
            }
        }
        _ => {}
    }
}

fn emit_usage(usage: Option<&Value>, events: &impl DriverEventSink) {
    let Some(usage) = usage else {
        return;
    };
    let total = [
        "inputTokens",
        "outputTokens",
        "cacheReadTokens",
        "cacheWriteTokens",
    ]
    .into_iter()
    .filter_map(|field| usage.get(field).and_then(Value::as_u64))
    .fold(0_u64, u64::saturating_add);
    if total > 0 {
        let _ = events.send(DriverEvent::UsageUpdated {
            context_tokens: Some(total),
            context_window: None,
        });
    }
}

fn turn_end_summary(data: &Value, reason: Option<&str>) -> Option<String> {
    match reason {
        Some("completed") => None,
        Some("max-tokens") => Some("DeepSeek Harness reached the model output limit".into()),
        Some("aborted") => Some("DeepSeek Harness turn was cancelled".into()),
        Some("blocked") => Some("DeepSeek Harness blocked the turn".into()),
        Some("error") => Some(
            data.pointer("/reason/error/message")
                .and_then(Value::as_str)
                .unwrap_or("DeepSeek Harness turn failed")
                .to_owned(),
        ),
        Some("interrupted") => Some("DeepSeek Harness recovered an interrupted turn".into()),
        Some(other) => Some(format!("DeepSeek Harness ended the turn: {other}")),
        None => Some("DeepSeek Harness ended the turn without a reason".into()),
    }
}

fn prompt(
    server: &PooledDeepSeekServer,
    session_id: &str,
    text: &str,
    mode: &str,
) -> anyhow::Result<Value> {
    server.rpc(
        "session.prompt",
        json!({
            "sessionId": session_id,
            "mode": mode,
            "content": [{"type": "text", "text": text}],
        }),
    )
}

struct HarnessCommandExecution {
    success: bool,
    text: Option<String>,
}

fn harness_command_name(line: &str) -> Option<&str> {
    line.strip_prefix('/')?
        .split_once(char::is_whitespace)
        .map(|(name, _)| name)
        .or_else(|| line.strip_prefix('/'))
        .filter(|name| !name.is_empty())
}

fn fetch_commands(
    server: &PooledDeepSeekServer,
    session_id: &str,
) -> anyhow::Result<Vec<ReportedCommand>> {
    let commands = server.rpc("commands/list", json!({"args": {"agentId": session_id}}))?;
    Ok(commands
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|command| {
            Some(ReportedCommand {
                name: command.get("name")?.as_str()?.to_owned(),
                description: command
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            })
        })
        .collect())
}

fn execute_harness_command(
    server: &PooledDeepSeekServer,
    session_id: &str,
    line: &str,
) -> anyhow::Result<HarnessCommandExecution> {
    let execution = server.execute_command(session_id, line)?;
    if execution.is_null() {
        bail!("unknown or malformed command: {line}");
    }
    let result = execution
        .get("result")
        .ok_or_else(|| anyhow!("DeepSeek Harness returned no command result"))?;
    let kind = result
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("DeepSeek Harness returned an invalid command result"))?;
    let text = result
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned);
    match kind {
        "success" => Ok(HarnessCommandExecution {
            success: true,
            text,
        }),
        "error" => Ok(HarnessCommandExecution {
            success: false,
            text: Some(text.unwrap_or_else(|| "DeepSeek Harness command failed".to_owned())),
        }),
        other => bail!("DeepSeek Harness returned unknown command result {other}"),
    }
}

fn apply_session_options(
    server: &PooledDeepSeekServer,
    session_id: &str,
    options: &SessionOptions,
    projections: Option<&Value>,
) -> anyhow::Result<()> {
    if let Some(model) = options.model.as_deref() {
        let (provider, model) = match model.split_once('/') {
            Some((provider, model)) => (provider.to_owned(), model),
            None => {
                let catalog = server.rpc("session.models", json!({"sessionId": session_id}))?;
                let provider = catalog
                    .pointer("/current/provider")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("DeepSeek Harness returned no current model provider"))?
                    .to_owned();
                (provider, model)
            }
        };
        let mut selection = json!({
            "sessionId": session_id,
            "provider": provider,
            "model": model,
        });
        if let Some(reasoning_effort) = options.reasoning_effort.as_deref() {
            selection["reasoningEffort"] = json!(reasoning_effort);
        }
        server.rpc("session.selectModel", selection)?;
    }

    let permission = if options.mode == RuntimeMode::FullAccess {
        "danger-full-access"
    } else {
        "workspace-write"
    };
    let current_permission = projections
        .and_then(|values| values.pointer("/permissions/currentValue"))
        .and_then(Value::as_str);
    if current_permission != Some(permission) {
        let execution =
            execute_harness_command(server, session_id, &format!("/permission {permission}"))?;
        if !execution.success {
            bail!(
                "permission command failed: {}",
                execution.text.unwrap_or_else(|| "unknown error".to_owned())
            );
        }
    }
    Ok(())
}

/// Older sessions can retain Harness's command-backed read-only state. Clear
/// it once while attaching; ordinary option changes no longer know about or
/// manipulate that state.
fn normalize_legacy_read_only_mode(
    server: &PooledDeepSeekServer,
    session_id: &str,
    projections: Option<&Value>,
) -> anyhow::Result<()> {
    if !legacy_read_only_mode_active(projections) {
        return Ok(());
    }
    let execution = execute_harness_command(server, session_id, "/plan off")?;
    if execution.success {
        Ok(())
    } else {
        bail!(
            "read-only cleanup command failed: {}",
            execution.text.unwrap_or_else(|| "unknown error".to_owned())
        )
    }
}

fn legacy_read_only_mode_active(projections: Option<&Value>) -> bool {
    let active = projections
        .and_then(|values| values.pointer("/plan/active"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pending = projections
        .and_then(|values| values.pointer("/plan/pending"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    active || pending
}

// The permission projection is included on the first page. Configuring a
// session must not page, sort and deduplicate the entire transcript.
fn fetch_projections(
    server: &PooledDeepSeekServer,
    session_id: &str,
) -> anyhow::Result<Option<Value>> {
    let mut page = server.rpc(
        "session.history",
        json!({"sessionId": session_id, "maxMessages": 1}),
    )?;
    Ok(page.pointer_mut("/projections/values").map(Value::take))
}

fn fetch_history(
    server: &PooledDeepSeekServer,
    session_id: &str,
    after: Option<i64>,
) -> anyhow::Result<HistorySnapshot> {
    read_history(session_id, after, |payload| {
        server.rpc("session.history", payload)
    })
}

fn history_seq(entry: &Value) -> Option<u64> {
    entry.get("event").unwrap_or(entry).get("seq")?.as_u64()
}

// At attach we only need the turn boundaries for forking. On reconnect,
// keep the missing suffix in provider order and stop at the known cursor.
fn read_history(
    session_id: &str,
    after: Option<i64>,
    mut fetch: impl FnMut(Value) -> anyhow::Result<Value>,
) -> anyhow::Result<HistorySnapshot> {
    let mut events = Vec::new();
    let mut projection_values = None;
    let mut before_seq = None;
    let mut last_seq = -1_i64;
    let mut last_turn_start = None;
    let mut completed_turn_seqs = Vec::new();
    loop {
        let mut payload = json!({"sessionId": session_id, "maxMessages": 200});
        if let Some(before_seq) = before_seq {
            payload["beforeSeq"] = json!(before_seq);
        }
        let mut page = fetch(payload)?;
        if projection_values.is_none() {
            projection_values = page.pointer_mut("/projections/values").map(Value::take);
        }
        let mut oldest = None;
        for entry in page
            .get_mut("events")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            let Some(seq) = history_seq(entry) else {
                continue;
            };
            oldest = Some(oldest.map_or(seq, |old: u64| old.min(seq)));
            let signed = i64::try_from(seq).unwrap_or(i64::MAX);
            last_seq = last_seq.max(signed);
            match entry.get("event").unwrap_or(entry)["type"].as_str() {
                Some("turn/start") => {
                    last_turn_start = Some(last_turn_start.map_or(seq, |last: u64| last.max(seq)))
                }
                Some("turn/end") => completed_turn_seqs.push(seq),
                _ => {}
            }
            if after.is_some_and(|cursor| signed > cursor) {
                events.push(entry.take());
            }
        }
        if page["hasMore"] != true || oldest == Some(0) {
            break;
        }
        let oldest = oldest.context("DeepSeek Harness history returned no pagination cursor")?;
        if after.is_some_and(|cursor| cursor >= 0 && oldest <= (cursor as u64) + 1) {
            break;
        }
        if before_seq.is_some_and(|before| oldest >= before) {
            bail!("DeepSeek Harness history pagination did not advance");
        }
        before_seq = Some(oldest);
    }
    events.sort_by_key(history_seq);
    events.dedup_by_key(|entry| history_seq(entry));
    completed_turn_seqs.sort_unstable();
    completed_turn_seqs.dedup();
    Ok(HistorySnapshot {
        events,
        projection_values,
        last_seq,
        turn_active: last_turn_start
            .is_some_and(|start| completed_turn_seqs.last().is_none_or(|end| start > *end)),
        completed_turn_seqs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_keeps_only_turn_boundaries_at_attach_and_missing_events_at_reconnect() {
        let fetch = |payload: Value| {
            assert_eq!(payload["sessionId"], "root");
            match payload["beforeSeq"].as_u64() {
                None => Ok(json!({"events":[
                    {"event":{"seq":6,"type":"turn/start"}},
                    {"seq":5,"type":"turn/end"},
                    {"event":{"seq":4,"type":"turn/start"}}
                ], "hasMore":true, "projections":{"values":{"title":"latest"}}})),
                Some(4) => Ok(json!({"events":[
                    {"seq":4,"type":"turn/start"}, {"event":{"seq":3,"type":"turn/end"}},
                    {"seq":1,"type":"turn/start"}
                ], "hasMore":false})),
                _ => panic!("unexpected page"),
            }
        };
        let baseline = read_history("root", None, fetch).unwrap();
        assert!(baseline.events.is_empty());
        assert!(baseline.turn_active);
        assert_eq!(baseline.last_seq, 6);
        assert_eq!(baseline.completed_turn_seqs, [3, 5]);
        assert_eq!(baseline.projection_values.unwrap()["title"], "latest");
        let resumed = read_history("root", Some(3), |payload| {
            assert!(payload.get("beforeSeq").is_none());
            fetch(payload)
        })
        .unwrap();
        assert_eq!(
            resumed
                .events
                .iter()
                .filter_map(history_seq)
                .collect::<Vec<_>>(),
            [4, 5, 6]
        );
        let overlap = read_history("root", Some(1), fetch).unwrap();
        assert_eq!(
            overlap
                .events
                .iter()
                .filter_map(history_seq)
                .collect::<Vec<_>>(),
            [3, 4, 5, 6]
        );
    }

    #[test]
    fn history_stops_on_a_stalled_cursor_instead_of_replaying_the_same_page() {
        let mut calls = 0;
        let result = read_history("root", None, |_| {
            calls += 1;
            assert!(calls <= 2);
            Ok(json!({"events":[{"event":{"seq":12}}],"hasMore":true}))
        });
        assert!(result.is_err());
        assert_eq!(calls, 2);
    }

    #[test]
    fn effort_without_a_model_cannot_be_acknowledged_as_applied() {
        let (commands, rx) = unbounded();
        let driver = DeepSeekDriver {
            server: None,
            session_id: "test".into(),
            cwd: std::path::PathBuf::new(),
            agent_preset: None,
            commands,
            completed_turn_seqs: Default::default(),
        };
        assert!(!driver.apply_options(SessionOptions {
            model: None,
            reasoning_effort: Some("high".into()),
            mode: RuntimeMode::Ask,
            service_tier: None,
            context_window: None,
        }));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn edit_policy_never_grants_shell_or_unknown_tools() {
        for name in ["edit", "write", "apply_patch", "bash", "mcp/edit", ""] {
            let payload = json!({"toolName": name});
            assert_eq!(
                auto_approve(RuntimeMode::AutoAcceptEdits, &payload),
                matches!(name, "edit" | "write")
            );
            assert!(!auto_approve(RuntimeMode::Ask, &payload));
            assert!(!auto_approve(RuntimeMode::Auto, &payload));
            assert!(auto_approve(RuntimeMode::FullAccess, &payload));
        }
        assert!(!auto_approve(RuntimeMode::AutoAcceptEdits, &json!({})));
    }

    #[test]
    fn legacy_read_only_projection_is_normalized_on_attach() {
        assert!(legacy_read_only_mode_active(Some(&json!({
            "plan": {"active": true, "pending": false}
        }))));
        assert!(legacy_read_only_mode_active(Some(&json!({
            "plan": {"active": false, "pending": true}
        }))));
        assert!(!legacy_read_only_mode_active(Some(&json!({
            "plan": {"active": false, "pending": false}
        }))));
    }

    #[test]
    fn question_answers_separate_provider_options_from_custom_text() {
        let questions = vec![DeepSeekPendingQuestion {
            id: "files".into(),
            option_labels: ["Source".to_owned(), "Tests".to_owned()]
                .into_iter()
                .collect(),
        }];
        let answers = deepseek_question_answers(
            &questions,
            &[UserInputAnswer {
                question_id: "files".into(),
                answers: vec!["Source".into(), "Also update docs".into()],
            }],
        );

        assert_eq!(answers[0]["selected"], json!(["Source"]));
        assert_eq!(answers[0]["custom"], "Also update docs");
    }

    fn harness() -> (
        Sender<DriverEvent>,
        crossbeam_channel::Receiver<DriverEvent>,
        StreamState,
    ) {
        let (events, event_rx) = unbounded();
        let state = StreamState {
            children: HashMap::new(),
            last_seq: -1,
            turn_active: false,
            command_names: HashSet::new(),
            completed_turn_seqs: Arc::new(Mutex::new(Vec::new())),
            streamed_blocks: HashMap::new(),
            tools: HashMap::new(),
            pending: HashMap::new(),
        };
        (events, event_rx, state)
    }

    #[test]
    fn replay_repairs_mixed_partial_blocks_without_repeating_streamed_content() {
        let (events, rx, mut state) = harness();
        for frame in [
            json!({"type":"assistant/chunk","seq":1,"data":{"chunk":{"type":"reasoning-delta","index":0,"text":"依据"}}}),
            json!({"type":"assistant/chunk","seq":2,"data":{"chunk":{"type":"text-delta","index":1,"text":"结果"}}}),
            json!({"type":"assistant/message","seq":3,"data":{"message":{"content":[
                {"type":"reasoning","text":"依据"},{"type":"text","text":"结果正确"},
                {"type":"tool-call","text":"private"},{"type":"text","text":"。"}
            ]}}}),
        ] {
            for _ in 0..2 {
                handle_session_event(&frame, None, &events, &mut state);
            }
        }
        assert!(matches!(rx.try_iter().collect::<Vec<_>>().as_slice(),[
            DriverEvent::ReasoningDelta(a),DriverEvent::TextDelta(b),
            DriverEvent::TextDelta(c),DriverEvent::TextDelta(d)
        ] if a=="依据" && b=="结果" && c=="正确" && d=="。"));
        assert!(state.streamed_blocks.is_empty());
    }

    #[test]
    fn child_withdrawals_remove_only_the_owners_requests_once() {
        let (events, rx, mut state) = harness();
        for owner in ["root", "child"] {
            state.pending.insert(
                owner.into(),
                PendingInteraction::Approval {
                    session_id: owner.into(),
                    rpc_id: owner.into(),
                    approval_id: "shared".into(),
                },
            );
        }
        state.pending.insert(
            "q".into(),
            PendingInteraction::Question {
                session_id: "child".into(),
                rpc_id: "q".into(),
                questions: vec![],
            },
        );
        withdraw_interactions(
            &mut state,
            "root",
            &json!({"type":"question/resolved","questionRpcId":"q"}),
            &events,
        );
        for _ in 0..2 {
            withdraw_interactions(
                &mut state,
                "child",
                &json!({"type":"approval/resolved","approvalId":"shared"}),
                &events,
            );
            withdraw_interactions(
                &mut state,
                "child",
                &json!({"type":"host/session-removed"}),
                &events,
            );
        }
        assert!(state.pending.contains_key("root"));
        assert!(matches!(rx.try_iter().collect::<Vec<_>>().as_slice(),[
            DriverEvent::RequestResolved{request_id:a},DriverEvent::RequestResolved{request_id:b}
        ] if a=="child" && b=="q"));
    }

    #[test]
    fn child_replay_repairs_partial_output_without_advancing_the_parent_cursor() {
        let (events, rx, mut state) = harness();
        let mut child = ChildSession::new("child", "root");
        for event in [
            json!({"type":"subagent/descriptor","seq":1,"data":{
                "mode":"continuable","label":"Review","agentModel":"model","persona":"private"}}),
            json!({"type":"turn/start","seq":2,"data":{"turn":1}}),
            json!({"type":"assistant/chunk","seq":3,"data":{"turn":1,"step":0,"chunk":{"type":"text-delta","text":"结果"}}}),
            json!({"type":"assistant/chunk","seq":3,"data":{"turn":1,"step":0,"chunk":{"type":"text-delta","text":"结果"}}}),
            json!({"type":"assistant/message","seq":4,"data":{"turn":1,"step":0,
                "message":{"content":[{"type":"reasoning","text":"private"},{"type":"text","text":"结果正确"}]}}}),
            json!({"type":"tool/call","seq":5,"data":{"name":"read"}}),
            json!({"type":"tool/result","seq":6,"data":{"message":{"content":[
                {"type":"tool-result","content":[{"type":"text","text":"read me"},{"type":"reasoning","text":"secret"}]}
            ]}}}),
        ] {
            child.event(&event, &events);
        }
        assert!(child.item.can_stop);
        assert_eq!(child.item.control_id.as_deref(), Some("child"));
        assert_eq!(child.item.parent_id.as_deref(), Some("root"));
        assert_eq!(child.item.title, "Review");
        assert_eq!(child.item.model.as_deref(), Some("model"));
        assert_eq!(
            child.interrupt_request("root", &child.item.key, "child"),
            Some(json!({"mode":"continuable","parentSessionId":"root","childSessionId":"child"}))
        );
        assert!(
            child
                .interrupt_request("root", &child.item.key, "root")
                .is_none()
        );
        state.children.insert("child".into(), child);
        emit_jobs(&json!({"sessionId":"root","jobs":[]}), &events, &state);
        let child = state.children.get_mut("child").unwrap();
        child.event(
            &json!({"type":"turn/end","seq":7,"data":{"reason":{"kind":"aborted"}}}),
            &events,
        );
        assert_eq!(child.item.status, BackgroundWorkStatus::Stopped);
        assert!(!child.item.can_stop);
        assert_eq!(state.last_seq, -1);
        let mut output = String::new();
        for event in rx.try_iter() {
            match event {
                DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta { key, delta }) => {
                    assert_eq!(key.kind, BackgroundWorkKind::Subagent);
                    output.push_str(&delta);
                }
                DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(item)) => {
                    assert_eq!(item.key.provider_id, "child")
                }
                DriverEvent::BackgroundWork(BackgroundWorkEvent::ReconcileLive { items }) => {
                    assert_eq!(items.len(), 1);
                    assert!(items[0].can_stop);
                }
                _ => panic!("child emitted a foreground event"),
            }
        }
        assert_eq!(output, "结果正确\n\n› read\nread me\n");
    }

    #[test]
    fn one_shot_and_unknown_children_have_no_interrupt_handle() {
        let (events, _rx, _) = harness();
        for mode in ["one-shot", "unknown"] {
            let mut child = ChildSession::new("child", "parent");
            child.describe(&json!({"mode":mode}));
            child.update(BackgroundWorkStatus::Running, &events);
            assert!(!child.item.can_stop);
            assert!(child.item.control_id.is_none());
            assert!(
                child
                    .interrupt_request("parent", &child.item.key, "child")
                    .is_none()
            );
        }
    }

    #[test]
    fn recognizes_only_leading_harness_commands() {
        assert_eq!(harness_command_name("/plan"), Some("plan"));
        assert_eq!(
            harness_command_name("/permission workspace-write"),
            Some("permission")
        );
        assert_eq!(harness_command_name("explain /plan"), None);
        assert_eq!(harness_command_name("/"), None);
    }

    #[test]
    fn fresh_session_creation_carries_the_agent_preset() {
        assert_eq!(
            session_create_payload(
                std::path::Path::new("/tmp/project"),
                "session-1",
                Some("code")
            ),
            json!({
                "cwd": "/tmp/project",
                "sessionId": "session-1",
                "agentPreset": "code"
            })
        );
        assert!(
            session_create_payload(std::path::Path::new("/tmp/project"), "session-2", None)
                .get("agentPreset")
                .is_none()
        );
    }

    #[test]
    fn native_turn_and_text_events_settle_once() {
        let (events, event_rx, mut state) = harness();
        handle_session_event(
            &json!({"type":"turn/start","seq":0,"time":1,"data":{"turn":0}}),
            None,
            &events,
            &mut state,
        );
        handle_session_event(
            &json!({
                "type":"assistant/chunk","seq":1,"time":2,
                "data":{"turn":0,"step":0,"chunk":{"type":"text-delta","index":0,"text":"OK"}}
            }),
            None,
            &events,
            &mut state,
        );
        handle_session_event(
            &json!({
                "type":"assistant/message","seq":2,"time":3,
                "data":{"turn":0,"step":0,"message":{"content":[{"type":"text","text":"OK"}]}}
            }),
            None,
            &events,
            &mut state,
        );
        handle_session_event(
            &json!({"type":"turn/end","seq":3,"time":4,"data":{"turn":0,"reason":{"kind":"completed"}}}),
            None,
            &events,
            &mut state,
        );

        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TextDelta(text) if text == "OK"));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: true, .. }
        ));
        assert!(
            event_rx.try_recv().is_err(),
            "assembled message must not duplicate streamed text"
        );
        assert_eq!(&*state.completed_turn_seqs.lock(), &[3]);
    }

    #[test]
    fn tool_views_preserve_native_title_and_kind() {
        let (events, event_rx, mut state) = harness();
        handle_session_event(
            &json!({
                "type":"tool/call","seq":1,"time":1,
                "data":{"turn":0,"step":0,"callId":"call-1","name":"bash","arguments":"{\"command\":\"pwd\"}"}
            }),
            Some(&json!({"for":"call","view":{"card":"terminal","title":"pwd","cwd":"/tmp"}})),
            &events,
            &mut state,
        );
        handle_session_event(
            &json!({
                "type":"tool/result","seq":2,"time":2,
                "data":{"turn":0,"step":0,"message":{"source":{"kind":"tool","callId":"call-1"},"content":[{"type":"tool-result","toolCallId":"call-1","content":[{"type":"text","text":"/tmp"}]}]}}
            }),
            Some(&json!({"for":"result","view":{"card":"terminal","output":"/tmp","exitCode":0}})),
            &events,
            &mut state,
        );

        let DriverEvent::RichActivity(started) = event_rx.recv().unwrap() else {
            panic!("expected the pending tool activity");
        };
        assert_eq!(started.kind, ActivityKind::Command);
        assert_eq!(started.title, "pwd");
        assert!(!started.complete);
        let DriverEvent::RichActivity(completed) = event_rx.recv().unwrap() else {
            panic!("expected the completed tool activity");
        };
        assert_eq!(completed.source_id.as_deref(), Some("call-1"));
        assert!(completed.complete);
    }

    #[test]
    fn projections_feed_title_and_native_context_pressure() {
        let (events, event_rx, _) = harness();
        emit_projection_values(
            &json!({
                "title":"Harness title",
                "contextPressure":{"pressureTokens":100,"projectedTokens":120,"contextWindow":8192}
            }),
            &events,
        );
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::AutoTitleUpdated(Some(title)) if title == "Harness title"
        ));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::UsageUpdated {
                context_tokens: Some(120),
                context_window: Some(8192)
            }
        ));
    }
}
