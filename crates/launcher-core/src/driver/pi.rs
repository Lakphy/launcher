//! Pi RPC transport, shared by Pi and Oh My Pi.
//!
//! Oh My Pi is a fork of Pi that kept the newline-delimited RPC transport but
//! renamed part of the surface: forking is `branch`, a run settles on
//! `agent_end` instead of `agent_settled`, and oversized frames are chunked
//! once protocol v2 is negotiated. [`PiFlavor`] carries those differences so
//! both providers share one transport instead of two near-copies.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow};
use crossbeam_channel::{Sender, bounded, unbounded};
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::subagent::field;
use super::{activity, computer_use as computer_use_runtime, subagent};
use crate::driver::{
    DriverControl, DriverEventSender, DriverEventSink, DriverStartOptions, SessionOptions,
};
use crate::model::{
    ActivityItem, ActivityKind, BackgroundWorkItem, BackgroundWorkKey, BackgroundWorkKind,
    BackgroundWorkStatus, DriverEvent, PermissionOption, ProviderResumeCursor, ReportedCommand,
    RuntimeMode, UserInputAnswer, UserInputOption, UserInputQuestion,
};

const RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// The handshake races the agent's own startup, so it needs more headroom than
/// a request against the already-running process. Pi loads extensions and
/// resources and, when model networking is on, refreshes its model catalog
/// before it reads stdin — it budgets 15 s for that refresh alone — and a
/// timed-out `get_state` there fails the whole session.
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);

/// Oh My Pi has to start a whole second agent to clone a session, so it needs
/// more headroom than a request against the already-running process.
const CLONE_TIMEOUT: Duration = Duration::from_secs(30);

/// Oh My Pi refuses to reassemble beyond this, so neither should Launcher.
const MAX_REASSEMBLED_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Which dialect of the Pi RPC protocol a session speaks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PiFlavor {
    Pi,
    OhMyPi,
}

impl PiFlavor {
    fn display_name(self) -> &'static str {
        match self {
            Self::Pi => "Pi",
            Self::OhMyPi => "Oh My Pi",
        }
    }

    fn diagnostic_provider(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::OhMyPi => "oh-my-pi",
        }
    }

    /// Pi has no permission system and only needs project-local files trusted;
    /// Oh My Pi does have one, and Launcher only ever runs these in Full access.
    fn full_access_arg(self) -> &'static str {
        match self {
            Self::Pi => "--approve",
            Self::OhMyPi => "--yolo",
        }
    }

    /// The event that means the run is over and no more work is scheduled.
    fn settled_event(self) -> &'static str {
        match self {
            Self::Pi => "agent_settled",
            Self::OhMyPi => "agent_end",
        }
    }

    fn session_info_event(self) -> &'static str {
        match self {
            Self::Pi => "session_info_changed",
            Self::OhMyPi => "session_info_update",
        }
    }

    fn session_info_title_field(self) -> &'static str {
        match self {
            Self::Pi => "name",
            Self::OhMyPi => "title",
        }
    }

    fn branch_messages_command(self) -> &'static str {
        match self {
            Self::Pi => "get_fork_messages",
            Self::OhMyPi => "get_branch_messages",
        }
    }

    fn branch_command(self) -> &'static str {
        match self {
            Self::Pi => "fork",
            Self::OhMyPi => "branch",
        }
    }

    /// Oh My Pi dropped Pi's opt-out env var; it gates its update check on a
    /// setting instead, and does it off the startup path either way.
    fn skips_version_check_by_env(self) -> bool {
        matches!(self, Self::Pi)
    }

    /// Only Oh My Pi chunks oversized frames, and only after it is asked to.
    fn negotiates_protocol_v2(self) -> bool {
        matches!(self, Self::OhMyPi)
    }

    /// Launcher's computer-use bridge is a Pi extension written against Pi's
    /// extension API. Oh My Pi ships its own `/computer` instead.
    fn supports_launcher_computer_use(self) -> bool {
        matches!(self, Self::Pi)
    }

    fn cursor(self, session_id: String, session_file: Option<PathBuf>) -> ProviderResumeCursor {
        match self {
            Self::Pi => ProviderResumeCursor::Pi {
                session_id,
                session_file,
            },
            Self::OhMyPi => ProviderResumeCursor::OhMyPi {
                session_id,
                session_file,
            },
        }
    }

    fn session_file_from_cursor(self, cursor: &ProviderResumeCursor) -> Option<&PathBuf> {
        match (self, cursor) {
            (Self::Pi, ProviderResumeCursor::Pi { session_file, .. })
            | (Self::OhMyPi, ProviderResumeCursor::OhMyPi { session_file, .. }) => {
                session_file.as_ref()
            }
            _ => None,
        }
    }

    fn owns_cursor(self, cursor: &ProviderResumeCursor) -> bool {
        matches!(
            (self, cursor),
            (Self::Pi, ProviderResumeCursor::Pi { .. })
                | (Self::OhMyPi, ProviderResumeCursor::OhMyPi { .. })
        )
    }
}

enum CommandMessage {
    Prompt(String),
    Steer(String),
    Cancel,
    StopChild(BackgroundWorkKey, String),
    CancelExtensionRequest(String),
    AnswerExtension(String, ExtensionAnswer),
    WatchDialogDeadline,
    Options(SessionOptions, Sender<bool>),
    Fork {
        turns_to_remove: usize,
        response: Sender<Result<ProviderResumeCursor, String>>,
    },
    Rename(String),
    Shutdown,
}

enum DialogKind {
    Confirm,
    Select(Vec<String>),
    Text,
}

struct ExtensionDialog {
    kind: DialogKind,
    deadline: Option<Instant>,
}

enum ExtensionAnswer {
    Confirm(bool),
    Input(Vec<UserInputAnswer>),
}

type Dialogs = Arc<Mutex<HashMap<String, ExtensionDialog>>>;

fn cancelled_dialog(id: &str) -> Value {
    json!({"type":"extension_ui_response", "id":id, "cancelled":true})
}

fn dialog_response(dialogs: &Dialogs, id: &str, answer: ExtensionAnswer) -> Option<Value> {
    // Removing first makes retries, late answers and second clients harmless.
    let dialog = dialogs.lock().remove(id)?;
    if dialog
        .deadline
        .is_some_and(|deadline| deadline <= Instant::now())
    {
        return Some(cancelled_dialog(id));
    }
    let mut response = json!({"type":"extension_ui_response", "id":id});
    match (dialog.kind, answer) {
        (DialogKind::Confirm, ExtensionAnswer::Confirm(confirmed)) => {
            response["confirmed"] = json!(confirmed);
        }
        (kind @ (DialogKind::Text | DialogKind::Select(_)), ExtensionAnswer::Input(answers)) => {
            let Some(value) = answers
                .into_iter()
                .find(|answer| answer.question_id == id)
                .and_then(|answer| answer.answers.into_iter().next())
            else {
                return Some(cancelled_dialog(id));
            };
            if let DialogKind::Select(options) = kind
                && !options.contains(&value)
            {
                return Some(cancelled_dialog(id));
            }
            response["value"] = Value::String(value);
        }
        _ => return Some(cancelled_dialog(id)),
    }
    Some(response)
}

fn resolve_dialogs(
    dialogs: &Dialogs,
    expired_at: Option<Instant>,
    events: &impl DriverEventSink,
    writer: &mut impl Write,
) -> std::io::Result<()> {
    let ids: Vec<_> = dialogs
        .lock()
        .extract_if(|_, dialog| {
            expired_at.is_none_or(|now| dialog.deadline.is_some_and(|deadline| deadline <= now))
        })
        .map(|(id, _)| id)
        .collect();
    for id in ids {
        let _ = events.send(DriverEvent::RequestResolved {
            request_id: id.clone(),
        });
        write_json_line(writer, &cancelled_dialog(&id))?;
    }
    Ok(())
}

fn extension_request(
    flavor: PiFlavor,
    value: &Value,
    dialogs: &Dialogs,
    commands: &Sender<CommandMessage>,
    events: &impl DriverEventSink,
) {
    let Some(method) = field(value, "method") else {
        return;
    };
    if method == "cancel" {
        if let Some(id) = field(value, "targetId").or_else(|| field(value, "id"))
            && dialogs.lock().remove(id).is_some()
        {
            let _ = events.send(DriverEvent::RequestResolved {
                request_id: id.to_owned(),
            });
        }
        return;
    }
    let Some(id) = field(value, "id") else { return };
    // OMP can request a masked input or HTML form. Neither is safe to
    // substitute with an unmasked, persisted text question.
    if value["secret"] == true || matches!(method, "form" | "ask") {
        let _ = commands.send(CommandMessage::CancelExtensionRequest(id.to_owned()));
        return;
    }
    let title = field(value, "title").unwrap_or_else(|| flavor.display_name());
    let (kind, event) = match method {
        "confirm" => (
            DialogKind::Confirm,
            DriverEvent::Permission {
                request_id: id.to_owned(),
                title: title.to_owned(),
                detail: field(value, "message").unwrap_or_default().to_owned(),
                options: vec![
                    PermissionOption {
                        id: "allow".into(),
                        label: tr!("permission.allow_once"),
                        allow: true,
                    },
                    PermissionOption {
                        id: "deny".into(),
                        label: tr!("common.deny"),
                        allow: false,
                    },
                ],
            },
        ),
        "select" | "input" | "editor" => {
            let options: Vec<_> = value["options"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .filter_map(|(i, label)| {
                    Some(UserInputOption {
                        label: label.as_str()?.to_owned(),
                        description: field(&value["optionDetails"][i], "description")
                            .map(str::to_owned),
                    })
                })
                .collect();
            let kind = if method == "select" {
                if options.is_empty() {
                    let _ = commands.send(CommandMessage::CancelExtensionRequest(id.to_owned()));
                    return;
                }
                DialogKind::Select(options.iter().map(|option| option.label.clone()).collect())
            } else {
                DialogKind::Text
            };
            let hint = field(value, "prefill").or_else(|| field(value, "placeholder"));
            let question = UserInputQuestion {
                id: id.to_owned(),
                header: flavor.display_name().into(),
                question: hint.map_or_else(|| title.to_owned(), |hint| format!("{title}\n{hint}")),
                options,
                multi_select: false,
            };
            (
                kind,
                DriverEvent::UserInputRequested {
                    request_id: id.to_owned(),
                    questions: vec![question],
                },
            )
        }
        _ => return, // Presentation-only methods have no response.
    };
    let deadline = value
        .get("timeout")
        .and_then(Value::as_f64)
        .filter(|ms| *ms != 0.0)
        .map(|ms| Instant::now() + Duration::from_millis(ms.clamp(0.0, i32::MAX as f64) as u64));
    {
        let mut pending = dialogs.lock();
        if pending.contains_key(id) {
            return;
        }
        pending.insert(id.to_owned(), ExtensionDialog { kind, deadline });
        if events.send(event).is_err() {
            pending.remove(id);
            let _ = commands.send(CommandMessage::CancelExtensionRequest(id.to_owned()));
            return;
        }
    }
    if deadline.is_some() {
        let _ = commands.send(CommandMessage::WatchDialogDeadline);
    }
}

enum PendingResponse {
    Request(Sender<Result<Value, String>>),
    Steer { message: String, deadline: Instant },
    Prompt,
    Compact(Instant),
    SessionStats(Instant),
    Rename(Instant),
}

impl PendingResponse {
    fn survives_turn(&self) -> bool {
        matches!(self, Self::Request(_) | Self::Rename(_))
    }

    fn is_turn_response(&self) -> bool {
        matches!(
            self,
            Self::Prompt | Self::Compact(_) | Self::SessionStats(_)
        )
    }
}

fn emit_pi_rpc_diagnostic(
    flavor: PiFlavor,
    name: &'static str,
    operation: &'static str,
    elapsed: Option<Duration>,
    error_hint: Option<&str>,
) {
    let mut event = launcher_diagnostics::Event::new(name);
    event.provider = Some(flavor.diagnostic_provider());
    event.operation = Some(operation);
    event.elapsed_ms = elapsed.map(|d| d.as_millis() as u64);
    if let Some(hint) = error_hint {
        event.describe(hint);
        event.error();
    } else {
        event.emit();
    }
}

type PendingResponses = Arc<Mutex<HashMap<String, PendingResponse>>>;

pub struct PiDriver {
    flavor: PiFlavor,
    commands: Sender<CommandMessage>,
    computer_use: Option<computer_use_runtime::ComputerUseRuntime>,
}

fn configure_pi_computer_use_command(
    command: &mut std::process::Command,
    config: Option<(&computer_use_runtime::ComputerUseConfig, &Path)>,
) {
    if let Some((config, extension)) = config {
        command
            .arg("--extension")
            .arg(extension)
            .arg("--skill")
            .arg(&config.skill_path)
            .env("LAUNCHER_JS_REPL_SERVER", &config.repl_path)
            .env("LAUNCHER_COMPUTER_USE_SERVER", &config.server_path)
            .env(
                "LAUNCHER_COMPUTER_USE_PROCESS_DIRECTORY",
                &config.process_directory,
            );
    }
}

impl PiDriver {
    pub fn start(
        flavor: PiFlavor,
        options: DriverStartOptions,
        events: DriverEventSender,
    ) -> anyhow::Result<Self> {
        let DriverStartOptions {
            binary,
            cwd,
            mode,
            model,
            reasoning_effort,
            service_tier: _,
            context_window: _,
            agent_preset: _,
            computer_use_enabled,
            provider_cursor,
        } = options;
        if mode != RuntimeMode::FullAccess {
            return Err(anyhow!(
                "{} currently supports Full access only",
                flavor.display_name()
            ));
        }
        let resume_session_file = match provider_cursor {
            Some(cursor) if flavor.owns_cursor(&cursor) => {
                let Some(session_file) = flavor.session_file_from_cursor(&cursor).cloned() else {
                    return Err(anyhow!(
                        "cannot resume {} because its native session file is missing",
                        flavor.display_name()
                    ));
                };
                Some(session_file)
            }
            Some(cursor) => {
                return Err(anyhow!(
                    "cannot resume {} from a {} cursor",
                    flavor.display_name(),
                    cursor.provider().display_name()
                ));
            }
            None => None,
        };
        if let Some(model) = model.as_deref() {
            parse_model_slug(model)?;
        }

        let computer_use = (computer_use_enabled && flavor.supports_launcher_computer_use())
            .then(|| computer_use_runtime::ComputerUseRuntime::start(events.clone()))
            .transpose()?;
        let pi_extension = computer_use
            .as_ref()
            .map(|_| crate::computer_use::pi_extension_path())
            .transpose()?;
        let mut command = crate::command_env::command(&binary);
        command.args(["--mode", "rpc", flavor.full_access_arg()]);
        if flavor.skips_version_check_by_env() {
            command.env("PI_SKIP_VERSION_CHECK", "1");
        }
        configure_pi_computer_use_command(
            &mut command,
            computer_use
                .as_ref()
                .zip(pi_extension.as_deref())
                .map(|(runtime, extension)| (&runtime.config, extension)),
        );
        let command = command
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (output, exit) = super::output::Exit::channel()?;
        let mut child = crate::command_env::spawn(command)
            .with_context(|| format!("failed to start `{} --mode rpc`", binary.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("{} stdin unavailable", flavor.display_name()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("{} stdout unavailable", flavor.display_name()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("{} stderr unavailable", flavor.display_name()))?;
        let stdout = output.watch(stdout);
        let stderr = output.watch(stderr);

        let (commands, command_rx) = unbounded();
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let omp_live = Arc::new(Mutex::new(HashMap::<String, BackgroundWorkItem>::new()));
        let dialogs = Dialogs::default();
        let reader_dialogs = dialogs.clone();
        let reader_live = omp_live.clone();
        let reader_pending = pending.clone();
        let reader_commands = commands.clone();
        let reader_events = events.clone();
        let reader_thread = thread::Builder::new()
            .name("launcher-pi-reader".into())
            .spawn(move || {
                let mut stream_state = PiStreamState {
                    dialogs: reader_dialogs,
                    omp_live: reader_live,
                    ..Default::default()
                };
                let mut chunks = ChunkAssembly::default();
                for line in BufReader::new(stdout).lines() {
                    match line {
                        Ok(line) if !line.trim().is_empty() => {
                            match serde_json::from_str::<Value>(&line) {
                                Ok(value) => {
                                    // A chunked frame arrives as an
                                    // uninterrupted run of `rpc_chunk`
                                    // envelopes that reassemble into one
                                    // logical message.
                                    match chunks.accept(value) {
                                        Ok(Some(value)) => handle_pi_message(
                                            flavor,
                                            value,
                                            &reader_pending,
                                            &reader_commands,
                                            &reader_events,
                                            &mut stream_state,
                                        ),
                                        Ok(None) => {}
                                        Err(error) => {
                                            let _ = reader_events.send(DriverEvent::Error(tr!(
                                                "errors.provider_transport_read",
                                                provider = flavor.display_name(),
                                                error = error
                                            )));
                                        }
                                    }
                                }
                                Err(error) => {
                                    let _ = reader_events.send(DriverEvent::Error(tr!(
                                        "errors.provider_invalid_json",
                                        provider = flavor.display_name(),
                                        error = error
                                    )));
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(error) => {
                            let _ = reader_events.send(DriverEvent::Error(tr!(
                                "errors.provider_transport_read",
                                provider = flavor.display_name(),
                                error = error
                            )));
                            break;
                        }
                    }
                }
                // Unblock anything waiting on an RPC reply immediately; the
                // process thread owns the `ProcessExited` announcement so a
                // non-zero exit can be reported before the runtime is torn down.
                fail_pending(
                    &reader_pending,
                    &format!("{} RPC process exited", flavor.display_name()),
                );
            })?;

        let writer_pending = pending;
        let writer_events = events.clone();
        thread::Builder::new()
            .name("launcher-pi-writer".into())
            .spawn(move || {
                let mut stdin = stdin;
                let mut next_request_id = 0_u64;
                let initialize = (|| -> Result<Value, String> {
                    // The agent does not answer until it has finished loading,
                    // so every handshake request gets the startup timeout.
                    // Negotiate before anything else so a large first response
                    // arrives chunked rather than shrunk to an error frame.
                    if flavor.negotiates_protocol_v2() {
                        send_request_with_timeout(
                            &mut stdin,
                            &writer_pending,
                            &mut next_request_id,
                            json!({"type": "negotiate_protocol", "protocolVersion": 2}),
                            INITIALIZE_TIMEOUT,
                        )?;
                    }
                    let _ = send_request_with_timeout(
                        &mut stdin,
                        &writer_pending,
                        &mut next_request_id,
                        json!({"type": "get_state"}),
                        INITIALIZE_TIMEOUT,
                    )?;
                    if let Some(session_file) = resume_session_file {
                        let response = send_request_with_timeout(
                            &mut stdin,
                            &writer_pending,
                            &mut next_request_id,
                            json!({
                                "type": "switch_session",
                                "sessionPath": session_file
                            }),
                            INITIALIZE_TIMEOUT,
                        )?;
                        if response.pointer("/data/cancelled").and_then(Value::as_bool)
                            == Some(true)
                        {
                            return Err(format!(
                                "{} session switch was cancelled",
                                flavor.display_name()
                            ));
                        }
                    }
                    if let Some(model) = model.as_deref() {
                        let (provider, model_id) =
                            parse_model_slug(model).map_err(|error| error.to_string())?;
                        let _ = send_request_with_timeout(
                            &mut stdin,
                            &writer_pending,
                            &mut next_request_id,
                            json!({
                                "type": "set_model",
                                "provider": provider,
                                "modelId": model_id
                            }),
                            INITIALIZE_TIMEOUT,
                        )?;
                    }
                    if let Some(level) = reasoning_effort.as_deref() {
                        let _ = send_request_with_timeout(
                            &mut stdin,
                            &writer_pending,
                            &mut next_request_id,
                            json!({"type": "set_thinking_level", "level": level}),
                            INITIALIZE_TIMEOUT,
                        )?;
                    }
                    send_request_with_timeout(
                        &mut stdin,
                        &writer_pending,
                        &mut next_request_id,
                        json!({"type": "get_state"}),
                        INITIALIZE_TIMEOUT,
                    )
                })();

                let state = match initialize {
                    Ok(state) => state,
                    Err(error) => {
                        let _ = writer_events.send(DriverEvent::Error(tr!(
                            "errors.initialize_provider",
                            provider = flavor.display_name(),
                            error = error
                        )));
                        let _ = writer_events.send(DriverEvent::TurnFinished {
                            success: false,
                            summary: Some(tr!(
                                "errors.provider_initialize_session",
                                provider = flavor.display_name()
                            )),
                        });
                        return;
                    }
                };
                let Some(cursor) = cursor_from_state(flavor, &state) else {
                    let _ = writer_events.send(DriverEvent::Error(tr!(
                        "errors.provider_no_session_id",
                        provider = flavor.display_name()
                    )));
                    let _ = writer_events.send(DriverEvent::TurnFinished {
                        success: false,
                        summary: Some(tr!(
                            "errors.provider_initialize_session",
                            provider = flavor.display_name()
                        )),
                    });
                    return;
                };
                if flavor == PiFlavor::OhMyPi {
                    // Optional on older servers. Keep startup independent of its reply.
                    let _ = write_json_line(&mut stdin, &json!({
                        "id":"launcher-subagent-subscription","type":"set_subagent_subscription","level":"events"
                    }));
                }
                let initial_usage = send_request(
                    &mut stdin,
                    &writer_pending,
                    &mut next_request_id,
                    json!({"type": "get_session_stats"}),
                )
                .ok()
                .and_then(|stats| pi_context_usage(&state, Some(&stats)))
                .or_else(|| pi_context_usage(&state, None));
                let _ = writer_events.send(DriverEvent::Connected {
                    provider_cursor: Some(cursor.clone()),
                });
                if let Some((context_tokens, context_window)) = initial_usage {
                    let _ = writer_events.send(DriverEvent::UsageUpdated {
                        context_tokens,
                        context_window,
                    });
                }
                if let Some(title) = state
                    .pointer("/data/sessionName")
                    .and_then(Value::as_str)
                    .filter(|title| !title.trim().is_empty())
                {
                    let _ =
                        writer_events.send(DriverEvent::AutoTitleUpdated(Some(title.to_owned())));
                }

                // Pi reports extension commands, prompts and skills on request;
                // Oh My Pi pushes its registry at startup and after reloads.
                // Track live non-skill command names reported by Pi so an
                // extension or prompt defining `/compact` or `/stats` is never
                // hijacked by Launcher's built-in RPC fallback.
                let mut reported_command_names: HashSet<String> = HashSet::new();
                if flavor == PiFlavor::Pi
                    && let Ok(catalog) = send_request(
                        &mut stdin,
                        &writer_pending,
                        &mut next_request_id,
                        json!({"type": "get_commands"}),
                    )
                {
                    let parsed = crate::slash_command_catalog::parse_pi_commands(&catalog);
                    for command in &parsed {
                        if command.scope != launcher_protocol::composer::CommandScope::Skill {
                            reported_command_names.insert(command.name.clone());
                        }
                    }
                    publish_commands(parsed, &writer_events);
                }

                // Both flavors expose setters for these, so changing either is
                // an RPC on the live session rather than a restart.
                let mut current_model = model;
                let mut current_effort = reasoning_effort.map(|requested| {
                    state.pointer("/data/thinkingLevel").and_then(Value::as_str).map(str::to_owned).unwrap_or(requested)
                });
                loop {
                    // The existing writer can sleep until the nearest timeout.
                    // No timer thread or polling is needed for an idle session.
                    let dialog_deadline = dialogs.lock().values().filter_map(|d| d.deadline).min();
                    let deadline = writer_pending.lock().values().filter_map(|pending| match pending {
                        PendingResponse::Steer { deadline, .. } => Some(*deadline),
                        _ => None,
                    }).chain(dialog_deadline).min();
                    let message = if let Some(deadline) = deadline {
                        match command_rx.recv_deadline(deadline) {
                            Ok(message) => message,
                            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                                let now = Instant::now();
                                expire_steers(&writer_pending, now, &writer_events);
                                if resolve_dialogs(&dialogs, Some(now), &writer_events, &mut stdin).is_err() {
                                    break;
                                }
                                continue;
                            }
                            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                        }
                    } else if let Ok(message) = command_rx.recv() {
                        message
                    } else {
                        break;
                    };
                    match message {
                        CommandMessage::Prompt(prompt) => {
                            let (rpc_op, result) = match classify_pi_prompt(
                                flavor,
                                &prompt,
                                &reported_command_names,
                            ) {
                                PiPromptDispatch::Compact(instructions) => {
                                    emit_pi_rpc_diagnostic(
                                        flavor,
                                        "driver.rpc_dispatched",
                                        "compact",
                                        None,
                                        None,
                                    );
                                    (
                                        Some("compact"),
                                        send_compact(
                                            &mut stdin,
                                            &writer_pending,
                                            &mut next_request_id,
                                            instructions,
                                        ),
                                    )
                                }
                                PiPromptDispatch::SessionStats => {
                                    emit_pi_rpc_diagnostic(
                                        flavor,
                                        "driver.rpc_dispatched",
                                        "stats",
                                        None,
                                        None,
                                    );
                                    (
                                        Some("stats"),
                                        send_get_session_stats(
                                            &mut stdin,
                                            &writer_pending,
                                            &mut next_request_id,
                                        ),
                                    )
                                }
                                PiPromptDispatch::Prompt => (
                                    None,
                                    send_prompt(
                                        &mut stdin,
                                        &writer_pending,
                                        &mut next_request_id,
                                        &prompt,
                                    ),
                                ),
                            };
                            if let Err(error) = result {
                                if let Some(op) = rpc_op {
                                    emit_pi_rpc_diagnostic(
                                        flavor,
                                        "driver.rpc_failed",
                                        op,
                                        None,
                                        Some(&error),
                                    );
                                }
                                let _ = writer_events.send(DriverEvent::Error(tr!(
                                    "errors.provider_rejected_prompt_detail",
                                    provider = flavor.display_name(),
                                    error = error
                                )));
                                let _ = writer_events.send(DriverEvent::TurnFinished {
                                    success: false,
                                    summary: Some(tr!(
                                        "errors.provider_rejected_prompt",
                                        provider = flavor.display_name()
                                    )),
                                });
                            }
                        }
                        CommandMessage::Steer(prompt) => {
                            send_steer(&mut stdin, &writer_pending, &mut next_request_id, prompt, &writer_events);
                        }
                        CommandMessage::StopChild(key, id) => {
                            if flavor != PiFlavor::OhMyPi
                                || key.kind != BackgroundWorkKind::Subagent
                                || key.provider_id != id
                                || !omp_live.lock().get(&id).is_some_and(|item| item.can_stop)
                            {
                                subagent::stop_failed(
                                    &writer_events,
                                    key,
                                    id,
                                    tr!("background.stop_not_running"),
                                );
                                continue;
                            }
                            match send_request(
                                &mut stdin,
                                &writer_pending,
                                &mut next_request_id,
                                json!({"type": "cancel_subagent", "subagentId": id}),
                            ) {
                                Ok(response) if response["data"]["cancelled"] == true => {}
                                Ok(_) => subagent::stop_failed(
                                    &writer_events,
                                    key,
                                    id,
                                    tr!("background.stop_not_running"),
                                ),
                                Err(error) => subagent::stop_failed(&writer_events, key, id, error),
                            }
                        }
                        CommandMessage::Cancel => {
                            if resolve_dialogs(&dialogs, None, &writer_events, &mut stdin).is_err() {
                                break;
                            }
                            if let Err(error) = send_request(
                                &mut stdin,
                                &writer_pending,
                                &mut next_request_id,
                                json!({"type": "abort"}),
                            ) {
                                let _ = writer_events.send(DriverEvent::Error(tr!(
                                    "errors.stop_provider",
                                    provider = flavor.display_name(),
                                    error = error
                                )));
                            }
                        }
                        CommandMessage::Options(options, ack) => {
                            let model_changed = options.model != current_model;
                            if model_changed {
                                let Some((provider, model_id)) = options.model.as_deref().and_then(|slug| parse_model_slug(slug).ok()) else {
                                    let _ = ack.send(false);
                                    continue;
                                };
                                let Ok(response) = send_request(
                                    &mut stdin, &writer_pending, &mut next_request_id,
                                    json!({"type":"set_model", "provider":provider, "modelId":model_id}),
                                ) else {
                                    let _ = ack.send(false);
                                    continue;
                                };
                                if let Some(window) = response.pointer("/data/contextWindow")
                                    .and_then(Value::as_u64).filter(|window| *window > 0)
                                {
                                    let _ = writer_events.send(DriverEvent::UsageUpdated {
                                        context_tokens: None, context_window: Some(window),
                                    });
                                }
                                current_model = options.model;
                            }
                            if options.reasoning_effort != current_effort || (model_changed && options.reasoning_effort.is_some()) {
                                let Some(level) = options.reasoning_effort.as_deref() else {
                                    let _ = ack.send(false);
                                    continue;
                                };
                                if send_request(
                                    &mut stdin, &writer_pending, &mut next_request_id,
                                    json!({"type":"set_thinking_level","level":level}),
                                ).is_err() {
                                    let _ = ack.send(false);
                                    continue;
                                }
                                // Pi clamps levels to the selected model and still returns
                                // success. Read back only on a live effort change, never on
                                // the streaming or ordinary prompt path.
                                if flavor == PiFlavor::Pi {
                                    let actual = send_request(
                                        &mut stdin, &writer_pending, &mut next_request_id,
                                        json!({"type":"get_state"}),
                                    ).ok().and_then(|state| {
                                        state.pointer("/data/thinkingLevel").and_then(Value::as_str).map(str::to_owned)
                                    });
                                    if actual.as_deref() != Some(level) {
                                        current_effort = actual;
                                        let _ = ack.send(false);
                                        continue;
                                    }
                                }
                                current_effort = options.reasoning_effort;
                            }
                            let _ = ack.send(true);
                        }
                        CommandMessage::WatchDialogDeadline => {}
                        CommandMessage::AnswerExtension(id, answer) => {
                            if let Some(reply) = dialog_response(&dialogs, &id, answer)
                                && write_json_line(&mut stdin, &reply).is_err() {
                                break;
                            }
                        }
                        CommandMessage::CancelExtensionRequest(id) => {
                            if write_json_line(&mut stdin, &cancelled_dialog(&id)).is_err() {
                                break;
                            }
                        }
                        CommandMessage::Fork {
                            turns_to_remove,
                            response,
                        } => {
                            let result = fork_pi_session(
                                flavor,
                                &mut stdin,
                                &writer_pending,
                                &mut next_request_id,
                                &binary,
                                &cwd,
                                &cursor,
                                turns_to_remove,
                            );
                            let _ = response.send(result);
                        }
                        CommandMessage::Rename(title) => {
                            // Only Pi RPC implements `set_session_name`; Oh My Pi
                            // does not expose a session-rename RPC command.
                            if flavor == PiFlavor::Pi {
                                next_request_id += 1;
                                let id = format!("launcher-{}", next_request_id);
                                writer_pending
                                    .lock()
                                    .insert(id.clone(), PendingResponse::Rename(Instant::now()));
                                emit_pi_rpc_diagnostic(
                                    flavor,
                                    "driver.rpc_dispatched",
                                    "rename",
                                    None,
                                    None,
                                );
                                if let Err(error) = write_json_line(
                                    &mut stdin,
                                    &json!({
                                        "id": id,
                                        "type": "set_session_name",
                                        "name": title,
                                    }),
                                ) {
                                    writer_pending.lock().remove(&id);
                                    emit_pi_rpc_diagnostic(
                                        flavor,
                                        "driver.rpc_failed",
                                        "rename",
                                        None,
                                        Some("transport write failed"),
                                    );
                                    let _ = writer_events.send(DriverEvent::Error(tr!(
                                        "errors.provider_transport_write",
                                        provider = flavor.display_name(),
                                        error = error
                                    )));
                                }
                            }
                        }
                        CommandMessage::Shutdown => {
                            let _ = resolve_dialogs(&dialogs, None, &writer_events, &mut stdin);
                            break;
                        }
                    }
                }
            })?;

        let last_visible_stderr = Arc::new(Mutex::new(None::<String>));
        let stderr_last_error = last_visible_stderr.clone();
        let stderr_events = events.clone();
        let stderr_thread = thread::Builder::new()
            .name("launcher-pi-stderr".into())
            .spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if line.to_ascii_lowercase().contains("error") {
                        let error = format!("{}: {}", flavor.display_name(), line.trim());
                        *stderr_last_error.lock() = Some(error.clone());
                        let _ = stderr_events.send(DriverEvent::Error(error));
                    }
                }
            })?;

        // Nothing signals or kills the agent process: it exits when the writer
        // thread drops its stdin. Something still has to reap it, or every
        // session that ever ran leaves a zombie behind for the life of the app.
        thread::Builder::new()
            .name("launcher-pi-process".into())
            .spawn(move || {
                let status = child.wait();
                drop(exit);
                let _ = reader_thread.join();
                let _ = stderr_thread.join();
                match status {
                    Ok(status) if !status.success() && last_visible_stderr.lock().is_none() => {
                        let _ = events.send(DriverEvent::Error(tr!(
                            "errors.provider_rpc_exited",
                            provider = flavor.display_name(),
                            status = status
                        )));
                    }
                    Err(error) => {
                        let _ = events.send(DriverEvent::Error(tr!(
                            "errors.read_provider_exit_status",
                            provider = format!("{} RPC", flavor.display_name()),
                            error = error
                        )));
                    }
                    _ => {}
                }
                let _ = events.send(DriverEvent::ProcessExited);
            })?;

        Ok(Self {
            flavor,
            commands,
            computer_use,
        })
    }
}

impl DriverControl for PiDriver {
    fn prompt(&self, prompt: String) {
        let _ = self.commands.send(CommandMessage::Prompt(prompt));
    }

    fn supports_steer(&self) -> bool {
        true
    }

    fn steer(&self, prompt: String) {
        let _ = self.commands.send(CommandMessage::Steer(prompt));
    }

    fn stop_background_work(&self, key: BackgroundWorkKey, control_id: String) {
        let _ = self
            .commands
            .send(CommandMessage::StopChild(key, control_id));
    }

    fn cancel(&self) {
        let _ = self.commands.send(CommandMessage::Cancel);
    }

    fn cancel_computer_use(&self) {
        if let Some(computer_use) = self.computer_use.as_ref() {
            computer_use.stop();
        }
    }

    fn respond(&self, request_id: String, option_id: String) {
        let _ = self.commands.send(CommandMessage::AnswerExtension(
            request_id,
            ExtensionAnswer::Confirm(option_id == "allow"),
        ));
    }

    fn respond_user_input(&self, request_id: String, answers: Vec<UserInputAnswer>) {
        let _ = self.commands.send(CommandMessage::AnswerExtension(
            request_id,
            ExtensionAnswer::Input(answers),
        ));
    }

    fn rename(&self, title: String) {
        let _ = self.commands.send(CommandMessage::Rename(title));
    }

    fn apply_options(&self, options: SessionOptions) -> bool {
        // Both flavors have setters for the model and thinking level, so those
        // apply to the live session. Neither exposes one for permissions — and
        // Launcher only runs them with Full access anyway, so a mode change asks
        // for a fresh start, which is where that is reported.
        if options.mode != RuntimeMode::FullAccess {
            return false;
        }
        let (ack, result) = bounded(1);
        self.commands
            .send(CommandMessage::Options(options, ack))
            .is_ok()
            && result.recv_timeout(RPC_TIMEOUT).unwrap_or(false)
    }

    fn fork(&self, turns_to_remove: usize) -> anyhow::Result<ProviderResumeCursor> {
        let (response_tx, response_rx) = bounded(1);
        self.commands
            .send(CommandMessage::Fork {
                turns_to_remove,
                response: response_tx,
            })
            .with_context(|| {
                format!(
                    "{} driver stopped before forking",
                    self.flavor.display_name()
                )
            })?;
        response_rx
            .recv_timeout(Duration::from_secs(60))
            .with_context(|| {
                format!(
                    "timed out waiting for {} conversation fork",
                    self.flavor.display_name()
                )
            })?
            .map_err(anyhow::Error::msg)
    }
}

impl Drop for PiDriver {
    fn drop(&mut self) {
        self.cancel_computer_use();
        let _ = self.commands.send(CommandMessage::Shutdown);
    }
}

fn send_request(
    stdin: &mut impl Write,
    pending: &PendingResponses,
    next_request_id: &mut u64,
    request: Value,
) -> Result<Value, String> {
    send_request_with_timeout(stdin, pending, next_request_id, request, RPC_TIMEOUT)
}

fn send_request_with_timeout(
    stdin: &mut impl Write,
    pending: &PendingResponses,
    next_request_id: &mut u64,
    mut request: Value,
    timeout: Duration,
) -> Result<Value, String> {
    *next_request_id += 1;
    let id = format!("launcher-{}", next_request_id);
    request["id"] = Value::String(id.clone());
    let (response_tx, response_rx) = bounded(1);
    pending
        .lock()
        .insert(id.clone(), PendingResponse::Request(response_tx));
    if let Err(error) = write_json_line(stdin, &request) {
        pending.lock().remove(&id);
        return Err(format!("transport write failed: {error}"));
    }
    match response_rx.recv_timeout(timeout) {
        Ok(response) => response,
        Err(_) => {
            pending.lock().remove(&id);
            Err(format!(
                "{} timed out after {}s",
                request["type"].as_str().unwrap_or("request"),
                timeout.as_secs()
            ))
        }
    }
}

// A steer may itself trigger an extension dialog. Leave the writer free
// to answer it. The reader must publish the reply before the next settle
// frame, otherwise the daemon closes the turn with a missing receipt.
fn send_steer(
    stdin: &mut impl Write,
    pending: &PendingResponses,
    next_request_id: &mut u64,
    message: String,
    events: &impl DriverEventSink,
) {
    *next_request_id += 1;
    let id = format!("launcher-{}", *next_request_id);
    let request = json!({"type":"steer","id":id,"message":message});
    pending.lock().insert(
        id.clone(),
        PendingResponse::Steer {
            message,
            deadline: Instant::now() + RPC_TIMEOUT,
        },
    );
    if let Err(error) = write_json_line(stdin, &request)
        && let Some(PendingResponse::Steer { message, .. }) = pending.lock().remove(&id)
    {
        let _ = events.send(DriverEvent::SteerUnconfirmed {
            message,
            reason: format!("transport write failed: {error}"),
        });
    }
}

fn expire_steers(pending: &PendingResponses, now: Instant, events: &impl DriverEventSink) {
    for (_, response) in pending.lock().extract_if(|_, response| {
        matches!(response, PendingResponse::Steer { deadline, .. } if *deadline <= now)
    }) {
        if let PendingResponse::Steer { message, .. } = response {
            let _ = events.send(DriverEvent::SteerUnconfirmed {
                message,
                reason: format!("steer timed out after {}s", RPC_TIMEOUT.as_secs()),
            });
        }
    }
}

fn parse_pi_compact_command(prompt: &str) -> Option<Option<&str>> {
    let trimmed = prompt.trim();
    if trimmed == "/compact" {
        return Some(None);
    }
    let after = trimmed.strip_prefix("/compact")?;
    let first = after.chars().next()?;
    if !first.is_whitespace() {
        return None;
    }
    let rest = after.trim();
    Some((!rest.is_empty()).then_some(rest))
}

fn send_turn_rpc(
    stdin: &mut impl Write,
    pending: &PendingResponses,
    next_request_id: &mut u64,
    entry: PendingResponse,
    mut payload: Value,
) -> Result<(), String> {
    *next_request_id += 1;
    let id = format!("launcher-{}", *next_request_id);
    payload["id"] = Value::String(id.clone());
    {
        let mut pending = pending.lock();
        // A response from an older turn RPC cannot settle the next turn.
        pending.retain(|_, response| response.survives_turn());
        pending.insert(id.clone(), entry);
    }
    if let Err(error) = write_json_line(stdin, &payload) {
        pending.lock().remove(&id);
        return Err(format!("transport write failed: {error}"));
    }
    Ok(())
}

fn send_compact(
    stdin: &mut impl Write,
    pending: &PendingResponses,
    next_request_id: &mut u64,
    instructions: Option<&str>,
) -> Result<(), String> {
    let mut payload = json!({"type": "compact"});
    if let Some(instructions) = instructions {
        payload["customInstructions"] = json!(instructions);
    }
    send_turn_rpc(
        stdin,
        pending,
        next_request_id,
        PendingResponse::Compact(Instant::now()),
        payload,
    )
}

fn send_get_session_stats(
    stdin: &mut impl Write,
    pending: &PendingResponses,
    next_request_id: &mut u64,
) -> Result<(), String> {
    send_turn_rpc(
        stdin,
        pending,
        next_request_id,
        PendingResponse::SessionStats(Instant::now()),
        json!({"type": "get_session_stats"}),
    )
}

fn format_pi_session_stats(data: &Value) -> String {
    if !data.is_object() {
        return tr!("pi_stats.unavailable");
    }
    let user = data
        .get("userMessages")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let assistant = data
        .get("assistantMessages")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let tools = data.get("toolCalls").and_then(Value::as_u64).unwrap_or(0);
    let input = data
        .pointer("/tokens/input")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = data
        .pointer("/tokens/output")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = data
        .pointer("/tokens/cacheRead")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write = data
        .pointer("/tokens/cacheWrite")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = data
        .pointer("/tokens/total")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cost = format!(
        "{:.4}",
        data.get("cost").and_then(Value::as_f64).unwrap_or(0.0)
    );
    format!(
        "**{}**\n\n- {}\n- {}\n- {}",
        tr!("pi_stats.title"),
        tr!(
            "pi_stats.messages",
            user = user,
            assistant = assistant,
            tools = tools
        ),
        tr!(
            "pi_stats.tokens",
            total = total,
            input = input,
            output = output,
            cache_read = cache_read,
            cache_write = cache_write
        ),
        tr!("pi_stats.cost", cost = cost),
    )
}

fn send_prompt(
    stdin: &mut impl Write,
    pending: &PendingResponses,
    next_request_id: &mut u64,
    prompt: &str,
) -> Result<(), String> {
    // OMP built-ins can hold the prompt response until compaction or another
    // command finishes. Do not apply the short control-RPC timeout or block
    // the writer from sending abort while waiting for that response.
    send_turn_rpc(
        stdin,
        pending,
        next_request_id,
        PendingResponse::Prompt,
        json!({"type": "prompt", "message": prompt}),
    )
}

fn write_json_line(writer: &mut impl Write, value: &Value) -> std::io::Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn fail_pending(pending: &PendingResponses, message: &str) {
    for (_, response) in pending.lock().drain() {
        if let PendingResponse::Request(response) = response {
            let _ = response.send(Err(message.to_owned()));
        }
    }
}

fn parse_model_slug(model: &str) -> anyhow::Result<(&str, &str)> {
    let Some((provider, model_id)) = model.trim().split_once('/') else {
        return Err(anyhow!(
            "models must use provider/model format; received `{model}`"
        ));
    };
    if provider.is_empty() || model_id.is_empty() {
        return Err(anyhow!(
            "models must use provider/model format; received `{model}`"
        ));
    }
    Ok((provider, model_id))
}

fn cursor_from_state(flavor: PiFlavor, response: &Value) -> Option<ProviderResumeCursor> {
    let session_id = response
        .pointer("/data/sessionId")
        .and_then(Value::as_str)?;
    let session_file = response
        .pointer("/data/sessionFile")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    Some(flavor.cursor(session_id.to_owned(), session_file))
}

/// Reassembles the `rpc_chunk` runs Oh My Pi emits for frames over its 1 MiB
/// stdout ceiling. Without this a large tool result degrades to an error frame
/// and the activity row renders empty.
#[derive(Default)]
struct ChunkAssembly {
    active: Option<PendingChunks>,
}

struct PendingChunks {
    chunk_id: String,
    count: u64,
    next_index: u64,
    byte_length: usize,
    data: Vec<u8>,
}

impl ChunkAssembly {
    /// Returns the logical message to dispatch, or `None` while a chunked
    /// frame is still arriving.
    fn accept(&mut self, value: Value) -> Result<Option<Value>, String> {
        if value.get("type").and_then(Value::as_str) != Some("rpc_chunk") {
            // The run must be uninterrupted, so anything else invalidates a
            // partial frame rather than silently splicing around it.
            if self.active.take().is_some() {
                return Err("chunked frame was interrupted".to_owned());
            }
            return Ok(Some(value));
        }
        let (chunk_id, index, count, byte_length, data) = (|| {
            Some((
                value.get("chunkId").and_then(Value::as_str)?,
                value.get("index").and_then(Value::as_u64)?,
                value.get("count").and_then(Value::as_u64)?,
                value.get("byteLength").and_then(Value::as_u64)?,
                value.get("data").and_then(Value::as_str)?,
            ))
        })()
        .ok_or_else(|| "chunk frame was malformed".to_owned())?;
        let byte_length = usize::try_from(byte_length)
            .map_err(|_| "chunked frame exceeds the reassembly limit".to_owned())?;
        if count == 0 || index >= count {
            self.active = None;
            return Err("chunk frame was malformed".to_owned());
        }
        if byte_length > MAX_REASSEMBLED_FRAME_BYTES {
            self.active = None;
            return Err("chunked frame exceeds the reassembly limit".to_owned());
        }
        let decoded = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data)
            .map_err(|error| format!("chunk payload was not valid base64: {error}"))?;

        let pending = match self.active.take() {
            Some(pending)
                if pending.chunk_id == chunk_id
                    && pending.count == count
                    && pending.byte_length == byte_length
                    && pending.next_index == index =>
            {
                pending
            }
            Some(_) => {
                return Err("chunked frame was interrupted".to_owned());
            }
            None if index == 0 => PendingChunks {
                chunk_id: chunk_id.to_owned(),
                count,
                next_index: 0,
                byte_length,
                data: Vec::with_capacity(byte_length),
            },
            None => return Err("chunked frame started mid-sequence".to_owned()),
        };
        let mut pending = pending;
        pending.data.extend_from_slice(&decoded);
        pending.next_index += 1;
        if pending.data.len() > pending.byte_length {
            return Err("chunked frame overran its declared length".to_owned());
        }
        if pending.next_index < pending.count {
            self.active = Some(pending);
            return Ok(None);
        }
        if pending.data.len() != pending.byte_length {
            return Err("chunked frame did not match its declared length".to_owned());
        }
        let text = String::from_utf8(pending.data)
            .map_err(|_| "chunked frame was not valid UTF-8".to_owned())?;
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|error| format!("chunked frame was not valid JSON: {error}"))
    }
}

/// Pi already computes context occupancy for its own footer. Prefer that
/// native value when session stats are available, and use the active model in
/// `get_state` for the window before the first assistant message arrives.
fn pi_context_usage(state: &Value, stats: Option<&Value>) -> Option<(Option<u64>, Option<u64>)> {
    let context = stats.and_then(|stats| stats.pointer("/data/contextUsage"));
    let tokens = context
        .and_then(|context| context.get("tokens"))
        .and_then(Value::as_u64);
    let window = context
        .and_then(|context| context.get("contextWindow"))
        .and_then(Value::as_u64)
        .or_else(|| {
            state
                .pointer("/data/model/contextWindow")
                .and_then(Value::as_u64)
        })
        .filter(|window| *window > 0);
    (tokens.is_some() || window.is_some()).then_some((tokens, window))
}

/// Pi's providers normally fill `totalTokens`, but Pi itself deliberately
/// falls back to the four component counters when a provider leaves it zero.
/// Keep Launcher's meter aligned with that provider-native calculation.
fn pi_message_context_tokens(message: &Value) -> Option<u64> {
    let usage = message.get("usage")?;
    usage
        .get("totalTokens")
        .and_then(Value::as_u64)
        .filter(|tokens| *tokens > 0)
        .or_else(|| {
            let total = ["input", "output", "cacheRead", "cacheWrite"]
                .into_iter()
                .filter_map(|field| usage.get(field).and_then(Value::as_u64))
                .fold(0_u64, u64::saturating_add);
            (total > 0).then_some(total)
        })
}

#[allow(clippy::too_many_arguments)]
fn fork_pi_session(
    flavor: PiFlavor,
    stdin: &mut impl Write,
    pending: &PendingResponses,
    next_request_id: &mut u64,
    binary: &Path,
    cwd: &Path,
    original_cursor: &ProviderResumeCursor,
    turns_to_remove: usize,
) -> Result<ProviderResumeCursor, String> {
    let name = flavor.display_name();
    let messages = send_request(
        stdin,
        pending,
        next_request_id,
        json!({"type": flavor.branch_messages_command()}),
    )?;
    let messages = messages
        .pointer("/data/messages")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{name} returned an invalid fork-message list"))?;

    // Keeping every turn is a whole-session copy, which Pi does in place and
    // Oh My Pi only does at launch. The out-of-process copy leaves this
    // session untouched, so it never needs restoring afterwards.
    if turns_to_remove == 0 && flavor == PiFlavor::OhMyPi {
        let session_file = flavor
            .session_file_from_cursor(original_cursor)
            .ok_or_else(|| format!("{name}'s original session file is unavailable"))?;
        return clone_ohmypi_session(binary, cwd, session_file);
    }

    let request = pi_fork_request(flavor, messages, turns_to_remove)?;
    let fork = send_request(stdin, pending, next_request_id, request)?;
    if fork.pointer("/data/cancelled").and_then(Value::as_bool) == Some(true) {
        return Err(format!("{name} session fork was cancelled"));
    }
    let fork_state = send_request(
        stdin,
        pending,
        next_request_id,
        json!({"type": "get_state"}),
    )?;
    let fork_cursor = cursor_from_state(flavor, &fork_state)
        .ok_or_else(|| format!("{name} did not report the forked session cursor"))?;

    let session_file = flavor
        .session_file_from_cursor(original_cursor)
        .ok_or_else(|| format!("{name}'s original session file is unavailable"))?;
    let switched = send_request(
        stdin,
        pending,
        next_request_id,
        json!({
            "type": "switch_session",
            "sessionPath": session_file
        }),
    )?;
    if switched.pointer("/data/cancelled").and_then(Value::as_bool) == Some(true) {
        return Err(format!(
            "{name} could not return to the source session after forking"
        ));
    }
    let restored_state = send_request(
        stdin,
        pending,
        next_request_id,
        json!({"type": "get_state"}),
    )?;
    let restored_cursor = cursor_from_state(flavor, &restored_state)
        .ok_or_else(|| format!("{name} did not report the restored source session"))?;
    if restored_cursor.native_id() != original_cursor.native_id() {
        return Err(format!(
            "{name} returned to the wrong source session after forking"
        ));
    }

    Ok(fork_cursor)
}

fn pi_fork_request(
    flavor: PiFlavor,
    messages: &[Value],
    turns_to_remove: usize,
) -> Result<Value, String> {
    let name = flavor.display_name();
    if turns_to_remove > messages.len() {
        return Err(format!(
            "{name} has only {} native turns, but Launcher needs to remove {turns_to_remove}",
            messages.len()
        ));
    }
    let retained_turns = messages.len() - turns_to_remove;
    if turns_to_remove == 0 {
        // Only reachable for Pi; Oh My Pi copies out of process instead.
        Ok(json!({"type": "clone"}))
    } else {
        let entry_id = messages
            .get(retained_turns)
            .and_then(|message| message.get("entryId"))
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{name} returned a fork message without an entry ID"))?;
        Ok(json!({"type": flavor.branch_command(), "entryId": entry_id}))
    }
}

/// Copies a whole Oh My Pi session by launching a throwaway agent with
/// `--fork`, which is the only place it exposes a full-session copy, then
/// reading back the session the copy landed in.
fn clone_ohmypi_session(
    binary: &Path,
    cwd: &Path,
    session_file: &Path,
) -> Result<ProviderResumeCursor, String> {
    let mut command = crate::command_env::command(binary);
    let command = command
        .args(["--mode", "rpc"])
        .arg(PiFlavor::OhMyPi.full_access_arg())
        .arg("--fork")
        .arg(session_file)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (output, exit) = super::output::Exit::channel().map_err(|e| e.to_string())?;
    let mut child = crate::command_env::spawn(command)
        .map_err(|error| format!("could not start Oh My Pi to copy the session: {error}"))?;
    let result = (|| {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Oh My Pi stdin unavailable".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Oh My Pi stdout unavailable".to_owned())?;
        let stdout = output.watch(stdout);
        let (tx, rx) = bounded(1);
        thread::Builder::new()
            .name("launcher-ohmypi-clone".into())
            .spawn(move || {
                let mut chunks = ChunkAssembly::default();
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    let Ok(value) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let Ok(Some(value)) = chunks.accept(value) else {
                        continue;
                    };
                    if value.get("id").and_then(Value::as_str) == Some("launcher-clone") {
                        let _ = tx.send(value);
                        break;
                    }
                }
            })
            .map_err(|error| format!("could not read the Oh My Pi session copy: {error}"))?;
        write_json_line(
            &mut stdin,
            &json!({"id": "launcher-clone", "type": "get_state"}),
        )
        .map_err(|error| format!("could not ask Oh My Pi for the copied session: {error}"))?;
        let state = rx
            .recv_timeout(CLONE_TIMEOUT)
            .map_err(|_| "timed out waiting for Oh My Pi to copy the session".to_owned())?;
        if state.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(state
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Oh My Pi could not copy the session")
                .to_owned());
        }
        cursor_from_state(PiFlavor::OhMyPi, &state)
            .ok_or_else(|| "Oh My Pi did not report the copied session cursor".to_owned())
    })();
    let _ = child.kill();
    let _ = child.wait();
    drop(exit);
    result
}

// Pi appends finalized messages to each task on message_end and
// tool_result_end. Track the consumed position rather than copying every
// sibling's accumulated output at each progress notification.
struct PiChild {
    item: BackgroundWorkItem,
    messages: usize,
    has_output: bool,
}

#[derive(Default)]
struct PiStreamState {
    dialogs: Dialogs,
    // Detached OMP tasks can outlive a turn. Retain only their metadata
    // and an incremental fingerprint of the current assistant message.
    omp_live: Arc<Mutex<HashMap<String, BackgroundWorkItem>>>,
    omp_streamed: HashMap<String, subagent::StreamedText>,
    omp_subscribed: bool,
    pi_calls: HashMap<String, HashMap<usize, PiChild>>,
    run_started: bool,
    message_saw_text: bool,
    message_saw_reasoning: bool,
    failed: bool,
    compaction_seq: u64,
    active_compaction_id: Option<String>,
    compaction_started_turn: bool,
    tools: HashMap<String, (ActivityKind, String)>,
}

impl PiStreamState {
    fn finish_turn(
        &mut self,
        pending: &PendingResponses,
        commands: &Sender<CommandMessage>,
        events: &impl DriverEventSink,
        success: bool,
        summary: Option<String>,
    ) {
        // TurnFinished settles unconfirmed submissions in the daemon. Retire
        // their RPC ids first, even when a late reply echoes the same text.
        pending
            .lock()
            .retain(|_, response| response.survives_turn());
        for (id, _) in self.dialogs.lock().drain() {
            let _ = commands.send(CommandMessage::CancelExtensionRequest(id.clone()));
            let _ = events.send(DriverEvent::RequestResolved { request_id: id });
        }
        let _ = events.send(DriverEvent::TurnFinished { success, summary });
        // Native OMP children can outlive the requesting turn.
        let omp_live = self.omp_live.clone();
        let omp_streamed = std::mem::take(&mut self.omp_streamed);
        let omp_subscribed = self.omp_subscribed;
        *self = Self {
            dialogs: self.dialogs.clone(),
            omp_live,
            omp_streamed,
            omp_subscribed,
            ..Self::default()
        };
    }

    fn omp_child(&mut self, event_type: &str, payload: &Value, events: &impl DriverEventSink) {
        let progress = &payload["progress"];
        let Some(id) = field(
            if event_type == "subagent_progress" {
                progress
            } else {
                payload
            },
            "id",
        ) else {
            return;
        };
        match event_type {
            "subagent_event" => {
                if !self.omp_live.lock().contains_key(id) {
                    return;
                }
                let event = &payload["event"];
                match field(event, "type") {
                    Some("message_update") => {
                        let part = &event["assistantMessageEvent"];
                        if field(part, "type") == Some("text_delta")
                            && let Some(delta) = part["delta"].as_str()
                        {
                            self.omp_streamed
                                .entry(id.to_owned())
                                .or_default()
                                .push(delta);
                            subagent::append(events, id, delta);
                        }
                    }
                    Some("message_end") if event["message"]["role"] == "assistant" => {
                        let text =
                            subagent::public_text(&event["message"]["content"]).collect::<String>();
                        let streamed = self.omp_streamed.remove(id).unwrap_or_default();
                        subagent::append(
                            events,
                            id,
                            streamed.missing_suffix(&text).unwrap_or(&text),
                        );
                    }
                    Some("tool_execution_start") => {
                        if let Some(name) = field(event, "toolName") {
                            subagent::append(events, id, &format!("\n{name}\n"));
                        }
                    }
                    Some("tool_execution_end") => {
                        subagent::append_result(events, id, &event["result"]["content"]);
                    }
                    _ => {}
                }
            }
            "subagent_lifecycle" => {
                let status = match field(payload, "status") {
                    Some("started") => BackgroundWorkStatus::Running,
                    Some("completed") => BackgroundWorkStatus::Completed,
                    Some("aborted") => BackgroundWorkStatus::Stopped,
                    Some("failed") => BackgroundWorkStatus::Failed,
                    _ => return,
                };
                self.omp_streamed.remove(id);
                let mut live = self.omp_live.lock();
                let item = if status.is_live() {
                    let mut item = subagent::new(
                        id,
                        field(payload, "description").or(Some(id)),
                        field(payload, "parentToolCallId"),
                        status,
                    );
                    item.role = field(payload, "agent").map(str::to_owned);
                    item.background = payload["detached"] == true;
                    // OMP requires a roster entry with a session file owned by
                    // this session. Never read the file or forward the path.
                    item.can_stop = self.omp_subscribed && field(payload, "sessionFile").is_some();
                    item.control_id = item.can_stop.then(|| id.to_owned());
                    item.parent_id = id.rsplit_once('.').and_then(|(parent, _)| {
                        live.contains_key(parent).then(|| parent.to_owned())
                    });
                    live.insert(id.to_owned(), item.clone());
                    item
                } else {
                    let Some(mut item) = live.remove(id) else {
                        return;
                    };
                    item.status = status;
                    item.control_id = None;
                    item
                };
                drop(live);
                subagent::publish(events, item);
            }
            "subagent_progress" => {
                let mut live = self.omp_live.lock();
                let Some(item) = live.get_mut(id) else { return };
                let task = field(payload, "assignment").or_else(|| field(payload, "task"));
                let description = field(progress, "description");
                let can_stop = self.omp_subscribed
                    && (item.can_stop || field(payload, "sessionFile").is_some());
                if task.is_none_or(|s| item.command.as_deref() == Some(s))
                    && description.is_none_or(|s| item.title == s)
                    && can_stop == item.can_stop
                {
                    return;
                }
                if let Some(task) = task {
                    item.command = Some(task.to_owned());
                }
                if let Some(description) = description {
                    item.title = description.chars().take(120).collect();
                }
                item.can_stop = can_stop;
                item.control_id = can_stop.then(|| id.to_owned());
                let update = item.clone();
                drop(live);
                subagent::publish(events, update);
            }
            _ => {}
        }
    }

    // The upstream Pi example extension reports accumulated snapshots, with a
    // stable position per task even for parallel runs using the same agent.
    fn tool_children(&mut self, flavor: PiFlavor, frame: &Value, events: &impl DriverEventSink) {
        let Some(call) = field(frame, "toolCallId") else {
            return;
        };
        let name = field(frame, "toolName");
        let event = field(frame, "type");
        let done = event == Some("tool_execution_end");
        let result = if done {
            &frame["result"]
        } else {
            &frame["partialResult"]
        };
        let details = &result["details"];
        if flavor == PiFlavor::OhMyPi {
            if self.omp_subscribed || name != Some("task") {
                return;
            }
            // Older servers expose only tool results. An async acknowledgement
            // is not a completion and has no cancellation handle.
            for record in details["results"].as_array().into_iter().flatten() {
                let (Some(id), Some(role)) = (field(record, "id"), field(record, "agent")) else {
                    continue;
                };
                let mut item = subagent::new(id, Some(id), Some(call), exit_status(record, done));
                item.command = field(record, "task").map(str::to_owned);
                item.role = Some(role.to_owned());
                item.output = field(record, "output").map(str::to_owned);
                item.duration_ms = record["durationMs"].as_u64();
                subagent::publish(events, item);
            }
            return;
        }
        if name != Some("subagent") && !self.pi_calls.contains_key(call) {
            return;
        }
        if event == Some("tool_execution_start") {
            let args = &frame["args"];
            let records = args["tasks"]
                .as_array()
                .or_else(|| args["chain"].as_array())
                .map(Vec::as_slice)
                .unwrap_or_else(|| std::slice::from_ref(args));
            for (index, record) in records.iter().enumerate() {
                if let (Some(agent), Some(task)) = (field(record, "agent"), field(record, "task")) {
                    let mut item = subagent::new(
                        &format!("{call}:{index}"),
                        Some(agent),
                        Some(call),
                        BackgroundWorkStatus::Starting,
                    );
                    item.role = Some(agent.to_owned());
                    item.command = Some(task.to_owned());
                    subagent::publish(events, item.clone());
                    self.pi_calls.entry(call.to_owned()).or_default().insert(
                        index,
                        PiChild {
                            item,
                            messages: 0,
                            has_output: false,
                        },
                    );
                }
            }
            return;
        }
        if matches!(
            field(details, "mode"),
            Some("single" | "parallel" | "chain")
        ) {
            for (index, record) in details["results"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                let (Some(role), Some(task)) = (field(record, "agent"), field(record, "task"))
                else {
                    continue;
                };
                let mut item = subagent::new(
                    &format!("{call}:{index}"),
                    Some(role),
                    Some(call),
                    exit_status(record, done),
                );
                item.command = Some(task.to_owned());
                item.role = Some(role.to_owned());
                item.model = field(record, "model").map(str::to_owned);
                item.detail = field(record, "errorMessage").map(str::to_owned);
                let calls = self.pi_calls.entry(call.to_owned()).or_default();
                let previous = calls.get(&index);
                let messages = record["messages"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let consumed = previous.map_or(0, |p| p.messages);
                let has_output = previous.is_some_and(|p| p.has_output);
                if let Some(p) = previous {
                    item.started_at_ms = p.item.started_at_ms;
                    if consumed >= messages.len()
                        && p.item.status == item.status
                        && p.item.command == item.command
                        && p.item.role == item.role
                        && p.item.model == item.model
                        && p.item.detail == item.detail
                    {
                        continue;
                    }
                }
                let mut text = String::new();
                for message in messages.get(consumed..).unwrap_or_default() {
                    let role = field(message, "role");
                    if !matches!(role, Some("assistant" | "toolResult")) {
                        continue;
                    }
                    for block in message["content"].as_array().into_iter().flatten() {
                        let value = match field(block, "type") {
                            Some("text") => field(block, "text"),
                            Some("toolCall") if role == Some("assistant") => field(block, "name"),
                            _ => None,
                        };
                        if let Some(value) = value {
                            if has_output || !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(value);
                        }
                    }
                }
                if done {
                    calls.remove(&index);
                } else {
                    calls.insert(
                        index,
                        PiChild {
                            item: item.clone(),
                            messages: messages.len().max(consumed),
                            has_output: has_output || !text.is_empty(),
                        },
                    );
                }
                if has_output {
                    subagent::append(events, &item.key.provider_id, &text);
                } else if !text.is_empty() {
                    item.output = Some(text);
                }
                subagent::publish(events, item);
            }
        }
        if done && let Some(remaining) = self.pi_calls.remove(call) {
            for PiChild { mut item, .. } in remaining.into_values() {
                item.status = if frame["isError"] == true {
                    BackgroundWorkStatus::Failed
                } else {
                    BackgroundWorkStatus::Stopped
                };
                subagent::publish(events, item);
            }
        }
    }
}

fn exit_status(record: &Value, done: bool) -> BackgroundWorkStatus {
    if !done {
        return if record["exitCode"] == -1 {
            BackgroundWorkStatus::Starting
        } else {
            BackgroundWorkStatus::Running
        };
    }
    match field(record, "stopReason") {
        Some("aborted") => BackgroundWorkStatus::Stopped,
        Some("error") => BackgroundWorkStatus::Failed,
        _ if record["exitCode"] == 0 => BackgroundWorkStatus::Completed,
        _ => BackgroundWorkStatus::Failed,
    }
}

fn handle_pi_message(
    flavor: PiFlavor,
    value: Value,
    pending: &PendingResponses,
    commands: &Sender<CommandMessage>,
    events: &impl DriverEventSink,
    state: &mut PiStreamState,
) {
    let event_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if flavor == PiFlavor::OhMyPi {
        if matches!(
            event_type,
            "subagent_event" | "subagent_lifecycle" | "subagent_progress"
        ) {
            state.omp_child(event_type, &value["payload"], events);
            return;
        }
        if event_type == "response" && field(&value, "id") == Some("launcher-subagent-subscription")
        {
            state.omp_subscribed = value["success"] == true && value["data"]["level"] == "events";
            return;
        }
    }
    if event_type == "response" {
        let Some(id) = value.get("id").and_then(Value::as_str) else {
            return;
        };
        let entry = {
            let mut map = pending.lock();
            match map.get(id) {
                Some(PendingResponse::Prompt) => {
                    let success = value.get("success").and_then(Value::as_bool) == Some(true);
                    let local_only =
                        value.pointer("/data/agentInvoked").and_then(Value::as_bool) == Some(false);
                    if success && !local_only {
                        // OMP may acknowledge a prompt before reporting that an
                        // extension handled it locally. Retain the id for that
                        // second response; normal agent completion retires it.
                        return;
                    }
                    map.remove(id)
                }
                Some(_) => map.remove(id),
                None => None,
            }
        };
        let Some(entry) = entry else {
            return;
        };
        match entry {
            PendingResponse::Rename(started) => {
                if value.get("success").and_then(Value::as_bool) != Some(true) {
                    let error = value
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("rename failed");
                    emit_pi_rpc_diagnostic(
                        flavor,
                        "driver.rpc_failed",
                        "rename",
                        Some(started.elapsed()),
                        Some(error),
                    );
                }
                return;
            }
            PendingResponse::Request(response) => {
                if value.get("success").and_then(Value::as_bool) == Some(true) {
                    let _ = response.send(Ok(value));
                } else {
                    let error = value
                        .get("error")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{} RPC command failed", flavor.display_name()));
                    let _ = response.send(Err(error));
                }
                return;
            }
            PendingResponse::Steer { message, .. } => {
                let reason = || {
                    field(&value, "error")
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{} steer RPC failed", flavor.display_name()))
                };
                let event = match value["success"].as_bool() {
                    Some(true) => DriverEvent::SteerAccepted { message },
                    Some(false) => DriverEvent::SteerRejected {
                        message,
                        reason: reason(),
                    },
                    None => DriverEvent::SteerUnconfirmed {
                        message,
                        reason: reason(),
                    },
                };
                let _ = events.send(event);
                return;
            }
            PendingResponse::Prompt
            | PendingResponse::Compact(_)
            | PendingResponse::SessionStats(_) => {
                let rpc_success = value.get("success").and_then(Value::as_bool) == Some(true);
                let success = rpc_success && !state.failed;
                if !state.run_started {
                    let _ = events.send(DriverEvent::TurnStarted);
                }
                match &entry {
                    PendingResponse::Compact(started) if !success => {
                        let hint = value
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("compaction failed");
                        emit_pi_rpc_diagnostic(
                            flavor,
                            "driver.rpc_failed",
                            "compact",
                            Some(started.elapsed()),
                            Some(hint),
                        );
                    }
                    PendingResponse::SessionStats(started) => {
                        if rpc_success {
                            let body = value
                                .get("data")
                                .map(format_pi_session_stats)
                                .unwrap_or_else(|| tr!("pi_stats.unavailable"));
                            let _ = events.send(DriverEvent::TextDelta(body));
                        } else {
                            let hint = value
                                .get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("stats failed");
                            emit_pi_rpc_diagnostic(
                                flavor,
                                "driver.rpc_failed",
                                "stats",
                                Some(started.elapsed()),
                                Some(hint),
                            );
                        }
                    }
                    _ => {}
                }
                let error = (!success).then(|| {
                    value
                        .get("error")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            if matches!(entry, PendingResponse::Compact(_)) && state.failed {
                                tr!("activity.compaction_failed")
                            } else {
                                format!("{} RPC command failed", flavor.display_name())
                            }
                        })
                });
                if let Some(error) = error.as_ref() {
                    let _ = events.send(DriverEvent::Error(error.clone()));
                }
                state.finish_turn(pending, commands, events, success, error);
                return;
            }
        }
    }

    if event_type == "available_commands_update" {
        publish_commands(
            crate::slash_command_catalog::parse_oh_my_pi_commands(&value),
            events,
        );
        return;
    }

    if event_type == flavor.session_info_event() {
        let title = value
            .get(flavor.session_info_title_field())
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned);
        let _ = events.send(DriverEvent::AutoTitleUpdated(title));
        return;
    }

    // Oh My Pi reuses `agent_end` for intermediate settles, flagging the real
    // one with `isTerminal`. Anything else here would end the turn early while
    // maintenance or async delivery still has work queued.
    if event_type == flavor.settled_event() {
        if value.get("isTerminal").and_then(Value::as_bool) == Some(false) {
            return;
        }
        if state.run_started {
            let summary = state.failed.then(|| {
                tr!(
                    "errors.provider_complete_turn",
                    provider = flavor.display_name()
                )
            });
            state.finish_turn(pending, commands, events, !state.failed, summary);
        }
        return;
    }

    match event_type {
        "compaction_start" => {
            state.compaction_seq = state.compaction_seq.saturating_add(1);
            let compaction_id = format!("pi-compaction-{}", state.compaction_seq);
            state.active_compaction_id = Some(compaction_id.clone());
            if !state.run_started {
                state.run_started = true;
                state.compaction_started_turn = true;
                let _ = events.send(DriverEvent::TurnStarted);
            }
            let _ = events.send(DriverEvent::RichActivity(ActivityItem::new(
                Some(compaction_id),
                ActivityKind::Plan,
                tr!("activity.compacting_context"),
                None,
                false,
            )));
        }
        "compaction_end" => {
            let aborted = value.get("aborted").and_then(Value::as_bool) == Some(true);
            let error = value
                .get("errorMessage")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let failed = aborted || error.is_some();
            if failed {
                state.failed = true;
                emit_pi_rpc_diagnostic(
                    flavor,
                    "driver.rpc_failed",
                    "compact",
                    None,
                    error.as_deref().or(Some("compaction aborted")),
                );
            }
            let title = if failed {
                tr!("activity.compaction_failed")
            } else {
                tr!("activity.compacted_context")
            };
            let compaction_id = state
                .active_compaction_id
                .take()
                .unwrap_or_else(|| format!("pi-compaction-{}", state.compaction_seq));
            let mut item = ActivityItem::new(
                Some(compaction_id),
                ActivityKind::Plan,
                title,
                error.clone(),
                true,
            );
            item.failed = failed;
            let _ = events.send(DriverEvent::RichActivity(item));
            // If background auto-compaction opened a synthetic turn with no
            // pending RPC waiting to settle it, close the turn here so
            // `run_started` does not stay wedged.
            let has_pending_turn = pending
                .lock()
                .values()
                .any(PendingResponse::is_turn_response);
            if state.compaction_started_turn && !has_pending_turn {
                state.finish_turn(pending, commands, events, !failed, error);
            }
        }
        "command_output" => {
            if let Some(text) = value
                .get("text")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                if !state.run_started {
                    state.run_started = true;
                    let _ = events.send(DriverEvent::TurnStarted);
                }
                // Each command_output is a complete output block, unlike
                // assistant deltas. Keep successive reports separated.
                let _ = events.send(DriverEvent::TextDelta(format!("{text}\n\n")));
            }
        }
        "agent_start" | "turn_start" => {
            if !state.run_started {
                state.run_started = true;
                state.failed = false;
                let _ = events.send(DriverEvent::TurnStarted);
            }
        }
        "message_start" => {
            if value.pointer("/message/role").and_then(Value::as_str) == Some("assistant") {
                state.message_saw_text = false;
                state.message_saw_reasoning = false;
            }
        }
        "message_update" => {
            let update = value.get("assistantMessageEvent").unwrap_or(&Value::Null);
            match update.get("type").and_then(Value::as_str) {
                Some("text_delta") => {
                    if let Some(delta) = update
                        .get("delta")
                        .and_then(Value::as_str)
                        .filter(|delta| !delta.is_empty())
                    {
                        state.message_saw_text = true;
                        let _ = events.send(DriverEvent::TextDelta(delta.to_owned()));
                    }
                }
                Some("thinking_delta") => {
                    if let Some(delta) = update
                        .get("delta")
                        .and_then(Value::as_str)
                        .filter(|delta| !delta.is_empty())
                    {
                        state.message_saw_reasoning = true;
                        let _ = events.send(DriverEvent::ReasoningDelta(delta.to_owned()));
                    }
                }
                Some("error") => {
                    state.failed = true;
                    let _ = events.send(DriverEvent::Error(pi_error_message(flavor, update)));
                }
                _ => {}
            }
        }
        "message_end" => {
            if value.pointer("/message/role").and_then(Value::as_str) == Some("assistant") {
                // This is the context the next call starts from, not the
                // cumulative billed total for the whole session.
                if let Some(tokens) = value.get("message").and_then(pi_message_context_tokens) {
                    let _ = events.send(DriverEvent::UsageUpdated {
                        context_tokens: Some(tokens),
                        context_window: None,
                    });
                }
                emit_completed_message_fallback(value.get("message"), events, state);
            }
        }
        "tool_execution_start" | "tool_execution_update" | "tool_execution_end" => {
            state.tool_children(flavor, &value, events);
            let id = value
                .get("toolCallId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let tool_name = value.get("toolName").and_then(Value::as_str);
            let (kind, mut title) = id
                .as_ref()
                .and_then(|id| state.tools.get(id))
                .cloned()
                .unwrap_or_else(|| {
                    tool_name
                        .map(|tool_name| (classify_tool(tool_name), tool_title(tool_name)))
                        .unwrap_or_else(|| (ActivityKind::Tool, tr!("activity.tool")))
                });
            if event_type == "tool_execution_start"
                && let Some(input_title) = activity::input_title(value.get("args"))
            {
                title = input_title;
            }
            if event_type == "tool_execution_start"
                && let Some(id) = id.as_ref()
            {
                state.tools.insert(id.clone(), (kind, title.clone()));
            }
            let arguments = (event_type == "tool_execution_start")
                .then(|| value.get("args"))
                .flatten();
            let result = match event_type {
                "tool_execution_update" => value.get("partialResult"),
                "tool_execution_end" => value.get("result"),
                _ => None,
            };
            // Pi's details may contain the entire child transcript, including
            // private thinking blocks. Only its public tool content belongs
            // on the parent activity.
            let output = result.and_then(|result| {
                if matches!(
                    (flavor, tool_name),
                    (PiFlavor::Pi, Some("subagent")) | (PiFlavor::OhMyPi, Some("task"))
                ) && result["details"]["results"].is_array()
                {
                    result.get("content")
                } else {
                    Some(result)
                }
            });
            let complete = event_type == "tool_execution_end";
            let failed = value.get("isError").and_then(Value::as_bool) == Some(true);
            let item = activity::tool_activity(
                id.clone(),
                kind,
                title,
                arguments,
                output,
                output,
                failed,
                complete,
            )
            .with_tool_name(tool_name);
            let _ = events.send(DriverEvent::RichActivity(item));
            if complete && let Some(id) = id {
                state.tools.remove(&id);
            }
        }
        "auto_retry_end" => {
            if value.get("success").and_then(Value::as_bool) == Some(true) {
                state.failed = false;
            } else {
                state.failed = true;
                let message = value
                    .get("finalError")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!("{} exhausted its automatic retries", flavor.display_name())
                    });
                let _ = events.send(DriverEvent::Error(message));
            }
        }
        "extension_ui_request" => {
            extension_request(flavor, &value, &state.dialogs, commands, events)
        }
        "extension_error" => {
            let _ = events.send(DriverEvent::Error(pi_error_message(flavor, &value)));
        }
        _ => {}
    }
}

#[derive(Debug, Eq, PartialEq)]
enum PiPromptDispatch<'a> {
    Compact(Option<&'a str>),
    SessionStats,
    Prompt,
}

fn classify_pi_prompt<'a>(
    flavor: PiFlavor,
    prompt: &'a str,
    reported_commands: &HashSet<String>,
) -> PiPromptDispatch<'a> {
    if flavor != PiFlavor::Pi {
        return PiPromptDispatch::Prompt;
    }
    if !reported_commands.contains("compact")
        && let Some(instructions) = parse_pi_compact_command(prompt)
    {
        return PiPromptDispatch::Compact(instructions);
    }
    if !reported_commands.contains("stats") && prompt.trim() == "/stats" {
        return PiPromptDispatch::SessionStats;
    }
    PiPromptDispatch::Prompt
}

fn publish_commands(
    commands: Vec<launcher_protocol::composer::SlashCommand>,
    events: &impl DriverEventSink,
) {
    let commands = commands
        .into_iter()
        .map(|command| ReportedCommand {
            name: command.name,
            description: command.description,
        })
        .collect();
    let _ = events.send(DriverEvent::AvailableCommands(commands));
}

fn emit_completed_message_fallback(
    message: Option<&Value>,
    events: &impl DriverEventSink,
    state: &mut PiStreamState,
) {
    let Some(content) = message
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)
    else {
        return;
    };
    for block in content {
        match block.get("type").and_then(Value::as_str) {
            Some("text") if !state.message_saw_text => {
                if let Some(text) = block
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    state.message_saw_text = true;
                    let _ = events.send(DriverEvent::TextDelta(text.to_owned()));
                }
            }
            Some("thinking") if !state.message_saw_reasoning => {
                if let Some(thinking) = block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .filter(|thinking| !thinking.is_empty())
                {
                    state.message_saw_reasoning = true;
                    let _ = events.send(DriverEvent::ReasoningDelta(thinking.to_owned()));
                }
            }
            _ => {}
        }
    }
}

fn pi_error_message(flavor: PiFlavor, value: &Value) -> String {
    value
        .get("error")
        .and_then(Value::as_str)
        .or_else(|| value.get("errorMessage").and_then(Value::as_str))
        .or_else(|| value.get("reason").and_then(Value::as_str))
        .map(str::to_owned)
        .unwrap_or_else(|| {
            tr!(
                "errors.provider_reported_error",
                provider = flavor.display_name()
            )
        })
}

fn classify_tool(name: &str) -> ActivityKind {
    ActivityKind::from_tool_name(name)
}

fn tool_title(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "bash" => tr!("activity.run_command"),
        "edit" => tr!("activity.edit_file"),
        "write" => tr!("activity.write_file"),
        "read" => tr!("activity.read_file"),
        "grep" => tr!("activity.search_files"),
        "find" => tr!("activity.find_files"),
        "ls" => tr!("activity.list_files"),
        _ => name.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pi_timeout_does_not_authorize_a_second_delivery() {
        let (pending, commands, _, mut state) = harness();
        let (events, rx) = unbounded();
        let mut wire = Vec::new();
        send_steer(&mut wire, &pending, &mut 0, "B".into(), &events);
        expire_steers(&pending, Instant::now() + RPC_TIMEOUT, &events);
        handle_pi_message(
            PiFlavor::Pi,
            json!({"type":"response","id":"launcher-1","success":false}),
            &pending,
            &commands,
            &events,
            &mut state,
        );
        assert!(
            matches!(rx.try_iter().collect::<Vec<_>>().as_slice(), [DriverEvent::SteerUnconfirmed { message, .. }] if message == "B")
        );
        assert!(pending.lock().is_empty());
        assert_eq!(String::from_utf8(wire).unwrap().lines().count(), 1);
    }

    #[test]
    fn steer_replies_settle_before_terminal_frames_and_do_not_cross_turns() {
        for flavor in [PiFlavor::Pi, PiFlavor::OhMyPi] {
            let (pending, commands, command_rx, mut state) = harness();
            let (events, rx) = unbounded();
            let mut wire = Vec::new();
            let mut n = 0;
            for message in ["accepted", "unknown", "repeat", "rejected"] {
                send_steer(&mut wire, &pending, &mut n, message.into(), &events);
            }
            for frame in [
                json!({"type":"agent_start"}),
                json!({"type":"extension_ui_request","method":"confirm","id":"open"}),
                json!({"type":"response","id":"launcher-4","success":false,"error":"busy"}),
                json!({"type":"response","id":"launcher-2","success":"invalid"}),
                json!({"type":"response","id":"launcher-1","success":true}),
                json!({"type":flavor.settled_event(),"isTerminal":true}),
            ] {
                handle_pi_message(flavor, frame, &pending, &commands, &events, &mut state);
            }
            assert!(matches!(rx.try_iter().collect::<Vec<_>>().as_slice(), [
                DriverEvent::TurnStarted,
                DriverEvent::Permission { .. },
                DriverEvent::SteerRejected { message:r, reason },
                DriverEvent::SteerUnconfirmed { message:u, .. },
                DriverEvent::SteerAccepted { message:a },
                DriverEvent::RequestResolved { request_id },
                DriverEvent::TurnFinished { success: true, .. }
            ] if r == "rejected" && reason == "busy" && u == "unknown" && a == "accepted" && request_id == "open"));
            assert!(
                matches!(command_rx.try_recv(), Ok(CommandMessage::CancelExtensionRequest(id)) if id == "open")
            );
            assert!(pending.lock().is_empty());
            send_steer(&mut wire, &pending, &mut n, "repeat".into(), &events);
            for id in ["launcher-3", "launcher-5", "launcher-5"] {
                handle_pi_message(
                    flavor,
                    json!({"type":"response","id":id,"success":true}),
                    &pending,
                    &commands,
                    &events,
                    &mut state,
                );
            }
            assert!(
                matches!(rx.try_iter().collect::<Vec<_>>().as_slice(), [DriverEvent::SteerAccepted {message}] if message == "repeat")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn extension_dialogs_round_trip_once_in_both_flavors() {
        for flavor in [PiFlavor::Pi, PiFlavor::OhMyPi] {
            let (events, rx) = crate::driver::test_event_channel();
            let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
            let driver = PiDriver::start(
                flavor,
                DriverStartOptions {
                    binary: cwd.join("src/driver/fixtures/pi-dialogs.sh"),
                    cwd: cwd.to_owned(),
                    mode: RuntimeMode::FullAccess,
                    model: None,
                    reasoning_effort: None,
                    service_tier: None,
                    context_window: None,
                    agent_preset: None,
                    computer_use_enabled: false,
                    provider_cursor: None,
                },
                events,
            )
            .unwrap();
            let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(matches!(next(), DriverEvent::Connected { .. }));
            let options = SessionOptions {
                mode: RuntimeMode::FullAccess,
                model: Some("test/model".into()),
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
            };
            assert!(driver.apply_options(options.clone()));
            for _ in 0..2 {
                assert!(!driver.apply_options(SessionOptions {
                    reasoning_effort: Some("invalid".into()),
                    ..options.clone()
                }));
            }
            if flavor == PiFlavor::Pi {
                assert!(matches!(next(), DriverEvent::AvailableCommands(_)));
            }
            driver.prompt("dialogs".into());
            assert!(matches!(next(), DriverEvent::TurnStarted));
            driver.steer("ask first".into());
            let DriverEvent::Permission {
                request_id, detail, ..
            } = next()
            else {
                panic!("missing confirm")
            };
            assert_eq!(detail, "Review");
            driver.respond(request_id.clone(), "deny".into());
            driver.respond(request_id, "allow".into());
            assert!(
                matches!(next(), DriverEvent::SteerAccepted { message } if message == "ask first")
            );
            for (id, answer) in [("two", "B"), ("three", "Ada"), ("four", "Updated")] {
                let DriverEvent::UserInputRequested {
                    request_id,
                    questions,
                } = next()
                else {
                    panic!("missing dialog {id}")
                };
                assert_eq!(request_id, id);
                match id {
                    "two" => assert_eq!(
                        questions[0].options[1].description.as_deref(),
                        Some("Plan B")
                    ),
                    "three" => assert!(questions[0].question.contains("Hint")),
                    "four" => assert!(questions[0].question.contains("Original")),
                    _ => unreachable!(),
                }
                driver.respond_user_input(
                    request_id,
                    vec![UserInputAnswer {
                        question_id: questions[0].id.clone(),
                        answers: vec![answer.to_owned()],
                    }],
                );
            }
            for expected in ["timeout", "withdrawn"] {
                assert!(
                    matches!(next(), DriverEvent::UserInputRequested {request_id,..} if request_id == expected)
                );
                assert!(
                    matches!(next(), DriverEvent::RequestResolved {request_id} if request_id == expected)
                );
                driver.respond_user_input(expected.into(), vec![]);
            }
            assert!(matches!(
                next(),
                DriverEvent::TurnFinished { success: true, .. }
            ));
            assert!(driver.apply_options(options.clone()));
            if flavor == PiFlavor::Pi {
                for (level, applied) in [
                    ("high", true),
                    ("xhigh", false),
                    ("xhigh", false),
                    ("low", true),
                ] {
                    assert_eq!(
                        driver.apply_options(SessionOptions {
                            reasoning_effort: Some(level.into()),
                            ..options.clone()
                        }),
                        applied
                    );
                }
            }
        }
    }

    #[test]
    fn unsafe_or_unsupported_dialogs_cancel_and_late_answers_do_not_revive_them() {
        let (pending, commands, responses, mut state) = harness();
        let (events, rx) = unbounded();
        for value in [
            json!({"type":"extension_ui_request", "method":"form", "id":"form", "html":"<form/>"}),
            json!({"type":"extension_ui_request", "method":"input", "id":"secret", "secret":true}),
            json!({"type":"extension_ui_request", "method":"select", "id":"bad", "options":[]}),
        ] {
            handle_pi_message(
                PiFlavor::OhMyPi,
                value,
                &pending,
                &commands,
                &events,
                &mut state,
            );
            assert!(matches!(
                responses.try_recv(),
                Ok(CommandMessage::CancelExtensionRequest(_))
            ));
        }
        assert!(rx.try_recv().is_err());
        for id in ["a", "b"] {
            handle_pi_message(
                PiFlavor::Pi,
                json!({"type":"extension_ui_request","id":id,"method":"confirm"}),
                &pending,
                &commands,
                &events,
                &mut state,
            );
            assert!(matches!(rx.try_recv(), Ok(DriverEvent::Permission { .. })));
        }
        let mut wire = Vec::new();
        resolve_dialogs(&state.dialogs, None, &events, &mut wire).unwrap();
        assert_eq!(String::from_utf8(wire).unwrap().lines().count(), 2);
        assert_eq!(
            rx.try_iter()
                .filter(|e| matches!(e, DriverEvent::RequestResolved { .. }))
                .count(),
            2
        );
        assert!(dialog_response(&state.dialogs, "a", ExtensionAnswer::Confirm(true)).is_none());
    }

    #[test]
    fn omp_child_stream_never_settles_main_and_can_outlive_it() {
        use crate::model::BackgroundWorkEvent;
        let (pending, commands, _rx, mut state) = harness();
        let (events, received) = unbounded();
        for frame in [
            json!({"type":"response","id":"launcher-subagent-subscription","success":true,"data":{"level":"events"}}),
            json!({"type":"agent_start"}),
            json!({"type":"subagent_lifecycle","payload":{"id":"a","agent":"scout","status":"started","parentToolCallId":"call","sessionFile":"child.jsonl","detached":true}}),
            json!({"type":"subagent_event","payload":{"id":"a","event":{"type":"agent_end","isTerminal":true}}}),
            json!({"type":"subagent_event","payload":{"id":"a","event":{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"child"}}}}),
            json!({"type":"subagent_event","payload":{"id":"a","event":{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"child"}]}}}}),
            json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"parent"}}),
            json!({"type":"agent_end","isTerminal":true}),
            json!({"type":"subagent_lifecycle","payload":{"id":"a","agent":"scout","status":"aborted","detached":true}}),
        ] {
            handle_pi_message(
                PiFlavor::OhMyPi,
                frame,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }
        let trace: Vec<_> = received.try_iter().collect();
        assert!(matches!(trace.as_slice(),[
            DriverEvent::TurnStarted,DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(child)),
            DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta{key,delta}),
            DriverEvent::TextDelta(parent),DriverEvent::TurnFinished{success:true,..},
            DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(end))
        ] if child.background && child.can_stop && child.origin_activity_id.as_deref()==Some("call") && key.provider_id=="a" && delta=="child" && parent=="parent" && !end.can_stop && end.status==BackgroundWorkStatus::Stopped));
        assert!(state.omp_live.lock().is_empty());
    }

    #[test]
    fn repeated_child_progress_only_publishes_changes() {
        use crate::model::BackgroundWorkEvent;
        let mut state = PiStreamState::default();
        let (events, received) = unbounded();
        let mut frame = json!({
            "type":"tool_execution_update","toolName":"subagent","toolCallId":"t",
            "partialResult":{"details":{"mode":"parallel","results":[
                {"agent":"helper","task":"test","exitCode":0,
                    "messages":[{"role":"assistant","content":[{"type":"text","text":"ok"}]}]},
                {"agent":"helper","task":"build","exitCode":-1,"messages":[]}
            ]}}
        });
        state.tool_children(PiFlavor::Pi, &frame, &events);
        state.tool_children(PiFlavor::Pi, &frame, &events);
        assert_eq!(received.try_iter().count(), 2);
        frame["partialResult"]["details"]["results"][1]["exitCode"] = json!(0);
        state.tool_children(PiFlavor::Pi, &frame, &events);
        assert!(matches!(
            received.try_iter().collect::<Vec<_>>().as_slice(),
            [DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(item))]
                if item.key.provider_id == "t:1" && item.status == BackgroundWorkStatus::Running
        ));

        state.omp_subscribed = true;
        let start = json!({"id":"a","status":"started","agent":"helper"});
        let progress = json!({
            "progress":{"id":"a","description":"check"},
            "task":"formatted prompt","assignment":"test","sessionFile":"child.jsonl"
        });
        state.omp_child("subagent_lifecycle", &start, &events);
        state.omp_child("subagent_progress", &progress, &events);
        state.omp_child("subagent_progress", &progress, &events);
        assert!(matches!(
            received.try_iter().collect::<Vec<_>>().as_slice(),
            [DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(child)),
             DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(updated))]
                if !child.can_stop && updated.can_stop && updated.command.as_deref() == Some("test")
        ));
    }

    #[test]
    fn pi_cumulative_messages_keep_large_public_output_in_order_once() {
        use crate::model::BackgroundWorkEvent;
        let (events, received) = unbounded();
        let mut state = PiStreamState::default();
        let long = "日志".repeat(50_000);
        let mut record = json!({"agent":"test","task":"review","exitCode":0,"messages":[
            {"role":"user","content":[{"type":"text","text":"private request"}]},
            {"role":"assistant","content":[{"type":"thinking","text":"private reasoning"},
                {"type":"text","text":"started"},{"type":"toolCall","name":"read"}]},
        ]});
        let mut feed = |record: &Value, done| {
            let details = json!({"mode":"single","results":[record]});
            let mut frame = json!({"toolName":"subagent","toolCallId":"t"});
            frame["type"] = if done {
                json!("tool_execution_end")
            } else {
                json!("tool_execution_update")
            };
            frame[if done { "result" } else { "partialResult" }] = json!({"details":details});
            state.tool_children(PiFlavor::Pi, &frame, &events);
        };
        feed(&record, false);
        record["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"toolResult","content":[
                {"type":"text","text":long},{"type":"image","data":"hidden"}
            ]}));
        feed(&record, false);
        feed(&record, false);
        record["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"assistant","content":[{"type":"text","text":"done"}]}));
        feed(&record, true);
        let mut output = String::new();
        for event in received.try_iter() {
            match event {
                DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(item)) => {
                    assert!(!item.output_truncated);
                    if let Some(text) = item.output {
                        output = text;
                    }
                }
                DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta { delta, .. }) => {
                    output.push_str(&delta)
                }
                _ => panic!("unexpected event"),
            }
        }
        assert_eq!(output, format!("started\nread\n{long}\ndone"));
    }

    #[test]
    fn pi_parallel_subagent_snapshots_keep_independent_sibling_results() {
        use crate::model::BackgroundWorkEvent;
        let (pending, commands, _rx, mut state) = harness();
        let (events, received) = unbounded();
        for frame in [
            json!({"type":"tool_execution_start","toolName":"subagent","toolCallId":"t","args":{"tasks":[{"agent":"helper","task":"test"},{"agent":"helper","task":"build"}]}}),
            json!({"type":"tool_execution_end","toolName":"subagent","toolCallId":"t","result":{"details":{"mode":"parallel","results":[{"agent":"helper","task":"test","exitCode":0,"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"hidden"},{"type":"text","text":"ok"}]}]},{"agent":"helper","task":"build","exitCode":1,"errorMessage":"failed"}]}}}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                frame,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }
        let trace: Vec<_> = received.try_iter().collect();
        assert!(matches!(trace.as_slice(),[
            DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(a)),DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(b)), DriverEvent::RichActivity(_),
            DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(done)),DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(failed)),DriverEvent::RichActivity(parent),
        ] if a.key!=b.key && a.key==done.key && b.key==failed.key && done.output.as_deref()==Some("ok") && done.status==BackgroundWorkStatus::Completed && failed.status==BackgroundWorkStatus::Failed && parent.output.is_none()));
    }

    use crossbeam_channel::TryRecvError;

    #[test]
    fn live_command_updates_reach_the_composer_and_clear_removed_commands() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        for entries in [
            json!([
                {"name": "compact", "source": "builtin", "description": "Compact context"},
                {"name": "skill:verify", "source": "skill", "description": "Verify changes"}
            ]),
            json!([]),
        ] {
            handle_pi_message(
                PiFlavor::OhMyPi,
                json!({"type": "available_commands_update", "commands": entries}),
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }
        let DriverEvent::AvailableCommands(reported) = event_rx.recv().unwrap() else {
            panic!("missing command update")
        };
        assert_eq!(
            reported
                .iter()
                .map(|command| command.name.as_str())
                .collect::<Vec<_>>(),
            ["compact", "verify"]
        );
        assert_eq!(reported[0].description, "Compact context");
        assert!(
            matches!(event_rx.recv().unwrap(), DriverEvent::AvailableCommands(commands) if commands.is_empty())
        );
        assert!(!state.run_started);
    }

    #[test]
    fn local_slash_command_output_and_completion_do_not_need_an_agent_turn() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        send_prompt(&mut Vec::new(), &pending, &mut 0, "/context").unwrap();
        for frame in [
            json!({"type": "response", "id": "launcher-1", "command": "prompt", "success": true}),
            json!({"type": "command_output", "text": "Available commands\n"}),
            json!({"type": "command_output", "text": "/compact"}),
            json!({"type": "response", "id": "launcher-1", "command": "prompt", "success": true, "data": {"agentInvoked": false}}),
            json!({"type": "agent_end", "isTerminal": true}),
        ] {
            handle_pi_message(
                PiFlavor::OhMyPi,
                frame,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }
        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        assert!(
            matches!(event_rx.recv().unwrap(), DriverEvent::TextDelta(text) if text == "Available commands\n\n\n")
        );
        assert!(
            matches!(event_rx.recv().unwrap(), DriverEvent::TextDelta(text) if text == "/compact\n\n")
        );
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: true, .. }
        ));
        assert!(event_rx.try_recv().is_err());
        assert!(pending.lock().is_empty());
    }

    #[test]
    fn asynchronous_prompt_errors_settle_only_the_current_prompt() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        let mut next = 0;
        let mut wire = Vec::new();
        send_prompt(&mut wire, &pending, &mut next, "/old").unwrap();
        send_prompt(&mut wire, &pending, &mut next, "/new").unwrap();
        handle_pi_message(
            PiFlavor::Pi,
            json!({"type": "response", "id": "launcher-1", "success": false, "error": "stale"}),
            &pending,
            &commands,
            &events,
            &mut state,
        );
        assert!(event_rx.try_recv().is_err());
        handle_pi_message(
            PiFlavor::Pi,
            json!({"type": "response", "id": "launcher-2", "success": false, "error": "command failed"}),
            &pending,
            &commands,
            &events,
            &mut state,
        );
        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        assert!(
            matches!(event_rx.recv().unwrap(), DriverEvent::Error(error) if error == "command failed")
        );
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: false, .. }
        ));
        assert!(pending.lock().is_empty());
        assert_eq!(String::from_utf8(wire).unwrap().lines().count(), 2);
    }
    fn harness() -> (
        PendingResponses,
        Sender<CommandMessage>,
        crossbeam_channel::Receiver<CommandMessage>,
        PiStreamState,
    ) {
        let (commands, receiver) = unbounded();
        (
            Arc::new(Mutex::new(HashMap::new())),
            commands,
            receiver,
            PiStreamState::default(),
        )
    }

    /// Drives the installed Pi RPC through one real provider turn. Ignored by
    /// default because it needs the CLI, credentials, and network access.
    #[test]
    #[ignore = "requires an installed, authenticated pi"]
    fn pi_context_usage_against_the_real_rpc() {
        let binary = crate::command_env::find_executable("pi").expect("pi is not installed");
        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = PiDriver::start(
            PiFlavor::Pi,
            DriverStartOptions {
                binary,
                cwd: std::env::temp_dir(),
                mode: RuntimeMode::FullAccess,
                model: None,
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                computer_use_enabled: false,
                provider_cursor: None,
            },
            events,
        )
        .expect("the Pi RPC session should start");

        let mut connected = false;
        let mut context_tokens = None;
        let mut context_window = None;
        while let Ok(event) = event_rx.recv_timeout(Duration::from_secs(30)) {
            match event {
                DriverEvent::Connected { .. } => {
                    connected = true;
                    break;
                }
                DriverEvent::Error(error) => panic!("Pi failed to initialize: {error}"),
                _ => {}
            }
        }
        assert!(connected, "Pi never reported its native session");

        driver.prompt("Reply with exactly: OK. Do not use any tools.".into());
        let mut finished = false;
        while let Ok(event) = event_rx.recv_timeout(Duration::from_secs(180)) {
            match event {
                DriverEvent::UsageUpdated {
                    context_tokens: tokens,
                    context_window: window,
                } => {
                    context_tokens = tokens.or(context_tokens);
                    context_window = window.or(context_window);
                }
                DriverEvent::TurnFinished { success, .. } => {
                    assert!(success, "Pi should finish the probe turn");
                    finished = true;
                    break;
                }
                DriverEvent::Error(error) => panic!("Pi reported: {error}"),
                _ => {}
            }
        }

        assert!(finished, "Pi never settled the probe turn");
        assert!(context_tokens.is_some_and(|tokens| tokens > 0));
        assert!(context_window.is_some_and(|window| window > 0));
    }

    #[test]
    fn model_and_thinking_changes_reach_the_running_session_but_mode_changes_do_not() {
        let (commands, command_rx) = unbounded();
        let driver = PiDriver {
            flavor: PiFlavor::Pi,
            commands,
            computer_use: None,
        };
        let options = |mode| SessionOptions {
            mode,
            model: Some("anthropic/claude-opus-5".to_owned()),
            reasoning_effort: Some("high".to_owned()),
            service_tier: None,
            context_window: None,
        };

        thread::scope(|scope| {
            for applied in [true, false] {
                let rx = &command_rx;
                let worker = scope.spawn(move || {
                    let CommandMessage::Options(_, ack) = rx.recv().unwrap() else {
                        panic!()
                    };
                    ack.send(applied).unwrap();
                });
                assert_eq!(
                    driver.apply_options(options(RuntimeMode::FullAccess)),
                    applied
                );
                worker.join().unwrap();
            }
        });

        // Pi has no permission setter and only runs with Full access.
        assert!(!driver.apply_options(options(RuntimeMode::Ask)));
        assert!(command_rx.try_recv().is_err());
    }

    #[test]
    fn pi_computer_use_uses_only_session_scoped_extension_and_skill_arguments() {
        let config = computer_use_runtime::ComputerUseConfig {
            server_path: PathBuf::from("/tmp/Launcher Computer Use"),
            repl_path: PathBuf::from("/Applications/Launcher.app/Resources/launcher_js_repl"),
            skill_path: PathBuf::from("/Applications/Launcher.app/Resources/skills/SKILL.md"),
            process_directory: PathBuf::from("/tmp/launcher-computer-use/session"),
        };
        let mut command = std::process::Command::new("pi");

        configure_pi_computer_use_command(
            &mut command,
            Some((
                &config,
                Path::new("/Applications/Launcher.app/Resources/computer-use/pi-extension.ts"),
            )),
        );

        let arguments = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            arguments,
            [
                "--extension",
                "/Applications/Launcher.app/Resources/computer-use/pi-extension.ts",
                "--skill",
                "/Applications/Launcher.app/Resources/skills/SKILL.md",
            ]
        );
        let environment = command
            .get_envs()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect::<HashMap<_, _>>();
        assert_eq!(
            environment.get("LAUNCHER_JS_REPL_SERVER"),
            Some(&Some(
                "/Applications/Launcher.app/Resources/launcher_js_repl".into()
            ))
        );
        assert_eq!(
            environment.get("LAUNCHER_COMPUTER_USE_PROCESS_DIRECTORY"),
            Some(&Some("/tmp/launcher-computer-use/session".into()))
        );
    }

    #[test]
    fn pi_fork_selects_the_first_removed_user_turn_or_clones_the_tip() {
        let messages = [
            json!({"entryId": "turn-1"}),
            json!({"entryId": "turn-2"}),
            json!({"entryId": "turn-3"}),
        ];
        assert_eq!(
            pi_fork_request(PiFlavor::Pi, &messages, 0).unwrap(),
            json!({"type": "clone"})
        );
        assert_eq!(
            pi_fork_request(PiFlavor::Pi, &messages, 2).unwrap(),
            json!({"type": "fork", "entryId": "turn-2"})
        );
        assert_eq!(
            pi_fork_request(PiFlavor::Pi, &messages, 3).unwrap(),
            json!({"type": "fork", "entryId": "turn-1"})
        );
        assert!(pi_fork_request(PiFlavor::Pi, &messages, 4).is_err());
    }

    #[test]
    fn streams_pi_text_reasoning_tools_and_settles_once() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        for value in [
            json!({"type": "agent_start"}),
            json!({"type": "turn_start"}),
            json!({
                "type": "message_update",
                "assistantMessageEvent": {"type": "thinking_delta", "delta": "checking"}
            }),
            json!({
                "type": "tool_execution_start",
                "toolCallId": "tool-1",
                "toolName": "read",
                "args": {"path": "src/main.rs", "title": "Inspect Pi source"}
            }),
            json!({
                "type": "tool_execution_end",
                "toolCallId": "tool-1",
                "toolName": "read",
                "result": {"content": "..."},
                "isError": false
            }),
            json!({
                "type": "message_update",
                "assistantMessageEvent": {"type": "text_delta", "delta": "done"}
            }),
            json!({"type": "agent_end", "willRetry": false}),
            json!({"type": "agent_settled"}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                value,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }

        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::ReasoningDelta(value) if value == "checking"
        ));
        let DriverEvent::RichActivity(started) = event_rx.recv().unwrap() else {
            panic!("expected a rich Pi tool activity");
        };
        assert_eq!(started.title, "Inspect Pi source");
        assert_eq!(started.kind, ActivityKind::FileRead);
        assert_eq!(started.display_target.as_deref(), Some("src/main.rs"));
        assert!(
            started
                .arguments
                .as_deref()
                .is_some_and(|arguments| arguments.contains("src/main.rs"))
        );
        assert!(!started.complete);
        let DriverEvent::RichActivity(completed) = event_rx.recv().unwrap() else {
            panic!("expected a completed rich Pi tool activity");
        };
        assert!(
            completed
                .output
                .as_deref()
                .is_some_and(|output| output.contains("..."))
        );
        assert!(completed.complete);
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TextDelta(value) if value == "done"
        ));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: true, .. }
        ));
        assert!(matches!(event_rx.try_recv(), Err(TryRecvError::Empty)));
    }

    /// Drives the installed Oh My Pi RPC through one real provider turn.
    /// Ignored by default because it needs the CLI, credentials, and network.
    #[test]
    #[ignore = "requires an installed, authenticated omp"]
    fn ohmypi_context_usage_against_the_real_rpc() {
        let binary = crate::command_env::find_executable("omp").expect("omp is not installed");
        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = PiDriver::start(
            PiFlavor::OhMyPi,
            DriverStartOptions {
                binary,
                cwd: std::env::temp_dir(),
                mode: RuntimeMode::FullAccess,
                model: None,
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                computer_use_enabled: false,
                provider_cursor: None,
            },
            events,
        )
        .expect("the Oh My Pi RPC session should start");

        let mut cursor = None;
        while let Ok(event) = event_rx.recv_timeout(Duration::from_secs(60)) {
            match event {
                DriverEvent::Connected { provider_cursor } => {
                    cursor = provider_cursor;
                    break;
                }
                DriverEvent::Error(error) => panic!("Oh My Pi failed to initialize: {error}"),
                _ => {}
            }
        }
        assert!(
            matches!(
                cursor,
                Some(ProviderResumeCursor::OhMyPi {
                    session_file: Some(_),
                    ..
                })
            ),
            "Oh My Pi should report its own cursor with a session file, got {cursor:?}"
        );

        driver.prompt("Reply with exactly: OK. Do not use any tools.".into());
        let mut finished = false;
        let mut context_tokens = None;
        let mut context_window = None;
        while let Ok(event) = event_rx.recv_timeout(Duration::from_secs(180)) {
            match event {
                DriverEvent::UsageUpdated {
                    context_tokens: tokens,
                    context_window: window,
                } => {
                    context_tokens = tokens.or(context_tokens);
                    context_window = window.or(context_window);
                }
                DriverEvent::TurnFinished { success, .. } => {
                    assert!(success, "Oh My Pi should finish the probe turn");
                    finished = true;
                    break;
                }
                DriverEvent::Error(error) => panic!("Oh My Pi reported: {error}"),
                _ => {}
            }
        }

        assert!(finished, "Oh My Pi never settled the probe turn");
        assert!(context_tokens.is_some_and(|tokens| tokens > 0));
        assert!(context_window.is_some_and(|window| window > 0));
    }

    #[test]
    fn ohmypi_branches_where_pi_forks_and_never_asks_it_to_clone() {
        let messages = [
            json!({"entryId": "turn-1"}),
            json!({"entryId": "turn-2"}),
            json!({"entryId": "turn-3"}),
        ];
        assert_eq!(
            pi_fork_request(PiFlavor::OhMyPi, &messages, 2).unwrap(),
            json!({"type": "branch", "entryId": "turn-2"})
        );
        assert!(pi_fork_request(PiFlavor::OhMyPi, &messages, 4).is_err());
    }

    /// Oh My Pi reuses `agent_end` for intermediate settles, so only the
    /// terminal one may end the turn.
    #[test]
    fn ohmypi_settles_on_the_terminal_agent_end_only() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        for value in [
            json!({"type": "agent_start"}),
            json!({
                "type": "message_update",
                "assistantMessageEvent": {"type": "text_delta", "delta": "done"}
            }),
            json!({"type": "agent_end", "isTerminal": false}),
            json!({"type": "agent_end", "messages": []}),
        ] {
            handle_pi_message(
                PiFlavor::OhMyPi,
                value,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }

        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TextDelta(value) if value == "done"
        ));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: true, .. }
        ));
        assert!(matches!(event_rx.try_recv(), Err(TryRecvError::Empty)));
    }

    /// Pi's own settle event carries no meaning for Oh My Pi, and vice versa.
    #[test]
    fn each_flavor_ignores_the_other_settle_and_title_events() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        for (flavor, value) in [
            (PiFlavor::OhMyPi, json!({"type": "agent_start"})),
            (PiFlavor::OhMyPi, json!({"type": "agent_settled"})),
            (
                PiFlavor::OhMyPi,
                json!({"type": "session_info_changed", "name": "Pi's spelling"}),
            ),
            (PiFlavor::Pi, json!({"type": "agent_end"})),
            (
                PiFlavor::Pi,
                json!({"type": "session_info_update", "title": "Oh My Pi's spelling"}),
            ),
        ] {
            handle_pi_message(flavor, value, &pending, &commands, &events, &mut state);
        }

        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        assert!(matches!(event_rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn ohmypi_session_titles_arrive_on_its_own_event() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        handle_pi_message(
            PiFlavor::OhMyPi,
            json!({"type": "session_info_update", "title": "Named by Oh My Pi"}),
            &pending,
            &commands,
            &events,
            &mut state,
        );
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::AutoTitleUpdated(Some(title)) if title == "Named by Oh My Pi"
        ));
    }

    #[test]
    fn chunked_frames_reassemble_and_reject_broken_runs() {
        use base64::Engine as _;
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);

        let payload = json!({"type": "response", "id": "launcher-1", "success": true});
        let bytes = serde_json::to_vec(&payload).unwrap();
        let (first, second) = bytes.split_at(bytes.len() / 2);
        let chunk = |index: u64, data: &[u8]| {
            json!({
                "type": "rpc_chunk",
                "chunkId": "rpc-1",
                "index": index,
                "count": 2,
                "byteLength": bytes.len(),
                "data": encode(data),
            })
        };

        let mut assembly = ChunkAssembly::default();
        assert_eq!(assembly.accept(chunk(0, first)).unwrap(), None);
        assert_eq!(assembly.accept(chunk(1, second)).unwrap(), Some(payload));

        // An ordinary frame passes straight through.
        let mut assembly = ChunkAssembly::default();
        let plain = json!({"type": "agent_start"});
        assert_eq!(assembly.accept(plain.clone()).unwrap(), Some(plain.clone()));

        // Anything interleaved into a run invalidates it rather than splicing.
        let mut assembly = ChunkAssembly::default();
        assert_eq!(assembly.accept(chunk(0, first)).unwrap(), None);
        assert!(assembly.accept(plain).is_err());
        assert!(assembly.active.is_none());

        // A run that starts mid-sequence is not a frame Launcher can trust.
        let mut assembly = ChunkAssembly::default();
        assert!(assembly.accept(chunk(1, second)).is_err());
    }

    #[test]
    fn session_name_changes_are_forwarded_as_automatic_titles() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();

        handle_pi_message(
            PiFlavor::Pi,
            json!({"type": "session_info_changed", "name": "Named by Pi"}),
            &pending,
            &commands,
            &events,
            &mut state,
        );
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::AutoTitleUpdated(Some(title)) if title == "Named by Pi"
        ));

        handle_pi_message(
            PiFlavor::Pi,
            json!({"type": "session_info_changed", "name": null}),
            &pending,
            &commands,
            &events,
            &mut state,
        );
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::AutoTitleUpdated(None)
        ));
    }

    #[test]
    fn tool_only_intermediate_message_does_not_emit_empty_text() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        handle_pi_message(
            PiFlavor::Pi,
            json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "toolCall", "id": "tool-1", "name": "read"}]
                }
            }),
            &pending,
            &commands,
            &events,
            &mut state,
        );

        assert!(matches!(event_rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn completed_message_is_used_when_deltas_were_not_streamed() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        handle_pi_message(
            PiFlavor::Pi,
            json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "reason"},
                        {"type": "text", "text": "answer"}
                    ]
                }
            }),
            &pending,
            &commands,
            &events,
            &mut state,
        );

        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::ReasoningDelta(value) if value == "reason"
        ));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TextDelta(value) if value == "answer"
        ));
    }

    #[test]
    fn context_usage_uses_pi_components_when_total_is_zero() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        handle_pi_message(
            PiFlavor::Pi,
            json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [],
                    "usage": {
                        "input": 33,
                        "output": 27,
                        "cacheRead": 5888,
                        "cacheWrite": 4,
                        "totalTokens": 0
                    }
                }
            }),
            &pending,
            &commands,
            &events,
            &mut state,
        );

        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::UsageUpdated {
                context_tokens: Some(5952),
                context_window: None
            }
        ));
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn session_stats_supply_pi_context_tokens_and_window() {
        let state = json!({"data": {"model": {"contextWindow": 200_000}}});
        let stats = json!({
            "data": {
                "contextUsage": {
                    "tokens": 6109,
                    "contextWindow": 1_000_000,
                    "percent": 0.6109
                }
            }
        });

        assert_eq!(
            pi_context_usage(&state, Some(&stats)),
            Some((Some(6109), Some(1_000_000)))
        );
        assert_eq!(pi_context_usage(&state, None), Some((None, Some(200_000))));
    }

    #[test]
    fn recoverable_tool_error_does_not_fail_the_turn() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        for value in [
            json!({"type": "agent_start"}),
            json!({
                "type": "tool_execution_end",
                "toolCallId": "tool-1",
                "toolName": "read",
                "result": {"error": "missing"},
                "isError": true
            }),
            json!({"type": "agent_settled"}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                value,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }

        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        let DriverEvent::RichActivity(completed) = event_rx.recv().unwrap() else {
            panic!("expected a completed rich Pi tool activity");
        };
        assert!(completed.failed);
        assert!(
            completed
                .output
                .as_deref()
                .is_some_and(|output| output.contains("missing"))
        );
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: true, .. }
        ));
    }

    #[test]
    fn successful_auto_retry_recovers_the_turn() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        for value in [
            json!({"type": "agent_start"}),
            json!({
                "type": "message_update",
                "assistantMessageEvent": {"type": "error", "error": "temporary"}
            }),
            json!({"type": "auto_retry_end", "success": true}),
            json!({"type": "agent_settled"}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                value,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }

        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::Error(_)));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: true, .. }
        ));
    }

    #[test]
    fn parse_pi_compact_command_accepts_optional_instructions() {
        assert_eq!(parse_pi_compact_command("/compact"), Some(None));
        assert_eq!(parse_pi_compact_command("  /compact  "), Some(None));
        assert_eq!(
            parse_pi_compact_command("/compact keep API notes"),
            Some(Some("keep API notes"))
        );
        assert_eq!(parse_pi_compact_command("/compacting"), None);
        assert_eq!(parse_pi_compact_command("please /compact"), None);
    }

    #[test]
    fn pi_compact_rpc_settles_on_success_and_failure_responses() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        send_compact(&mut Vec::new(), &pending, &mut 0, None).unwrap();
        // Omit echoed `command` field to ensure settlement keys off PendingResponse::Compact.
        for frame in [
            json!({"type": "compaction_start", "reason": "manual"}),
            json!({"type": "compaction_end", "reason": "manual", "aborted": false}),
            json!({"id": "launcher-1", "type": "response", "success": true, "data": {}}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                frame,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }
        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::RichActivity(item) if !item.complete
        ));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::RichActivity(item) if item.complete && !item.failed
        ));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: true, .. }
        ));

        // Failure / abort path: aborted compaction propagates `success: false`.
        let mut next_id = 1;
        send_compact(&mut Vec::new(), &pending, &mut next_id, None).unwrap();
        for frame in [
            json!({"type": "compaction_start", "reason": "manual"}),
            json!({"type": "compaction_end", "reason": "manual", "aborted": true, "errorMessage": "cancelled"}),
            json!({"id": "launcher-2", "type": "response", "success": true, "data": {}}),
        ] {
            handle_pi_message(
                PiFlavor::Pi,
                frame,
                &pending,
                &commands,
                &events,
                &mut state,
            );
        }
        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::RichActivity(item) if !item.complete
        ));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::RichActivity(item) if item.complete && item.failed
        ));
        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::Error(_)));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: false, .. }
        ));

        // Direct RPC error response settles cleanly.
        send_compact(&mut Vec::new(), &pending, &mut next_id, None).unwrap();
        handle_pi_message(
            PiFlavor::Pi,
            json!({"id": "launcher-3", "type": "response", "success": false, "error": "nothing to compact"}),
            &pending,
            &commands,
            &events,
            &mut state,
        );
        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::Error(msg) if msg == "nothing to compact"
        ));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: false, .. }
        ));
    }

    #[test]
    fn pi_stats_rpc_formats_and_settles_session_stats() {
        let (pending, commands, _command_rx, mut state) = harness();
        let (events, event_rx) = unbounded();
        send_get_session_stats(&mut Vec::new(), &pending, &mut 0).unwrap();
        handle_pi_message(
            PiFlavor::Pi,
            json!({
                "id": "launcher-1",
                "type": "response",
                "success": true,
                "data": {
                    "userMessages": 3,
                    "assistantMessages": 3,
                    "toolCalls": 5,
                    "tokens": {"input": 1200, "output": 450, "cacheRead": 800, "cacheWrite": 100, "total": 2550},
                    "cost": 0.0425
                }
            }),
            &pending,
            &commands,
            &events,
            &mut state,
        );
        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        let DriverEvent::TextDelta(text) = event_rx.recv().unwrap() else {
            panic!("expected stats markdown delta");
        };
        assert!(text.contains("2550"));
        assert!(text.contains("$0.0425"));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: true, .. }
        ));

        // Null `data` renders localized unavailable message rather than fake zeros.
        assert_eq!(
            format_pi_session_stats(&Value::Null),
            tr!("pi_stats.unavailable")
        );
    }

    #[test]
    fn pi_prompt_dispatch_yields_to_extension_or_project_overrides() {
        let empty = std::collections::HashSet::new();
        assert_eq!(
            classify_pi_prompt(PiFlavor::Pi, "/compact keep todos", &empty),
            PiPromptDispatch::Compact(Some("keep todos"))
        );
        assert_eq!(
            classify_pi_prompt(PiFlavor::Pi, "/stats", &empty),
            PiPromptDispatch::SessionStats
        );

        let overrides = std::collections::HashSet::from(["compact".to_owned(), "stats".to_owned()]);
        assert_eq!(
            classify_pi_prompt(PiFlavor::Pi, "/compact keep todos", &overrides),
            PiPromptDispatch::Prompt
        );
        assert_eq!(
            classify_pi_prompt(PiFlavor::Pi, "/stats", &overrides),
            PiPromptDispatch::Prompt
        );
        assert_eq!(
            classify_pi_prompt(PiFlavor::OhMyPi, "/compact", &empty),
            PiPromptDispatch::Prompt
        );
    }
}
