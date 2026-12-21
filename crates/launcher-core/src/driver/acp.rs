//! Agent Client Protocol transport backed by the official Rust SDK.
//!
//! The SDK owns JSON-RPC framing, request IDs, response routing, cancellation,
//! unknown-method errors, stdio lifetime, and protocol type validation. Launcher
//! only adapts typed ACP messages to its provider-neutral [`DriverEvent`]s.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use agent_client_protocol::v1::schema::{
    CancelNotification, ContentBlock, InitializeResponse, LoadSessionRequest, NewSessionRequest,
    PermissionOptionKind, PromptRequest, PromptResponse, RequestId, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, ResumeSessionRequest,
    SelectedPermissionOutcome, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigOptionValue, SessionConfigSelectOptions, SessionId, SessionModeId,
    SessionModeState, SessionNotification, SetSessionConfigOptionRequest, SetSessionModeRequest,
    StopReason, TextContent, ToolKind,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, Client, Handled, LineDirection, UntypedMessage,
};
use anyhow::{Context as _, anyhow};
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::subagent::field;
use super::{activity, subagent};
use crate::driver::{
    DriverControl, DriverEventSender, DriverEventSink, DriverStartOptions, SessionOptions,
};
use crate::model::{
    ActivityKind, BackgroundWorkItem, BackgroundWorkKey, BackgroundWorkKind, BackgroundWorkStatus,
    DriverEvent, PermissionOption, ProviderKind, ProviderResumeCursor, RuntimeMode,
    UserInputAnswer, UserInputOption, UserInputQuestion,
};
use launcher_protocol::model_catalog::{
    CursorModelSelection, cursor_suffix_has, normalize_cursor_reasoning_effort,
    resolve_cursor_model,
};

enum CommandMessage {
    Prompt(String),
    Steer(String),
    Cancel,
    StopChild {
        key: BackgroundWorkKey,
        control_id: String,
    },
    Respond {
        request_id: String,
        option_id: String,
    },
    RespondUserInput {
        request_id: String,
        answers: Vec<UserInputAnswer>,
    },
    Options(SessionOptions, crossbeam_channel::Sender<bool>),
    Shutdown,
}

pub struct AcpDriver {
    commands: smol::channel::Sender<CommandMessage>,
    supports_steer: bool,
    mode: RuntimeMode,
    computer_use: Option<super::support::HeadlessComputerUseRuntime>,
}

/// Per-provider launch details. Everything after process launch is ACP.
struct AcpLaunch {
    args: Vec<String>,
    env: Vec<(String, String)>,
}

fn launch_for(
    provider: ProviderKind,
    mode: RuntimeMode,
    reasoning_effort: Option<&str>,
) -> anyhow::Result<AcpLaunch> {
    match provider {
        ProviderKind::Antigravity => {
            let mut args = vec!["acp".into()];
            if mode == RuntimeMode::FullAccess {
                args.push("--dangerously-skip-permissions".into());
            }
            Ok(AcpLaunch {
                args,
                env: Vec::new(),
            })
        }
        ProviderKind::Cursor => Ok(AcpLaunch {
            args: vec!["acp".into()],
            env: Vec::new(),
        }),
        ProviderKind::Grok => {
            let mut args = vec!["agent".into()];
            if let Some(effort) = reasoning_effort.filter(|effort| !effort.is_empty()) {
                args.push("--reasoning-effort".into());
                args.push(effort.to_owned());
            }
            args.push("stdio".into());
            Ok(AcpLaunch {
                args,
                env: vec![("GROK_OAUTH2_REFERRER".into(), "launcher".into())],
            })
        }
        ProviderKind::Fx => Ok(AcpLaunch {
            args: vec!["acp".into()],
            env: Vec::new(),
        }),
        ProviderKind::Kimi => Ok(AcpLaunch {
            args: vec!["acp".into()],
            env: Vec::new(),
        }),
        _ => Err(anyhow!(
            "{} does not speak the Agent Client Protocol",
            provider.display_name()
        )),
    }
}

impl AcpDriver {
    pub fn start(
        provider: ProviderKind,
        options: DriverStartOptions,
        events: DriverEventSender,
    ) -> anyhow::Result<Self> {
        let DriverStartOptions {
            binary,
            cwd,
            mode,
            model,
            reasoning_effort,
            service_tier,
            context_window,
            agent_preset: _,
            computer_use_enabled,
            provider_cursor,
        } = options;
        let fork_context = match &provider_cursor {
            Some(ProviderResumeCursor::Cursor { fork_context, .. })
            | Some(ProviderResumeCursor::Antigravity { fork_context, .. }) => fork_context.clone(),
            _ => None,
        };
        let resume_session_id = match provider_cursor {
            Some(cursor) if cursor.provider() == provider => {
                let id = cursor.native_id();
                if id.trim().is_empty() && fork_context.is_none() {
                    return Err(anyhow!(
                        "Cannot restore ACP session without a native session ID"
                    ));
                }
                (!id.trim().is_empty()).then(|| id.to_owned())
            }
            Some(cursor) => {
                return Err(anyhow!(
                    "cannot resume {} from a {} cursor",
                    provider.display_name(),
                    cursor.provider().display_name()
                ));
            }
            None => None,
        };

        let launch = launch_for(provider, mode, reasoning_effort.as_deref())?;
        let computer_use = (provider == ProviderKind::Grok && computer_use_enabled)
            .then(|| super::support::HeadlessComputerUseRuntime::start(provider, events.clone()))
            .transpose()?;
        let grok_title_home = computer_use
            .as_ref()
            .and_then(super::support::HeadlessComputerUseRuntime::grok_home)
            .map(ToOwned::to_owned);
        let stderr_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let agent = sdk_agent(
            &binary,
            &cwd,
            launch,
            computer_use.as_ref().map(|runtime| &runtime.config),
            stderr_lines.clone(),
        )?;
        let (commands, command_rx) = smol::channel::unbounded();
        let provider_name = provider.display_name();
        let thread_events = events.clone();

        thread::Builder::new()
            .name(format!("launcher-{}-acp", provider.id()))
            .spawn(move || {
                if let Err(error) = crate::command_env::unblock_sigchld_for_current_thread() {
                    let _ = thread_events.send(DriverEvent::Error(format!(
                        "{provider_name}: failed to normalize the provider signal mask: {error}"
                    )));
                    let _ = thread_events.send(DriverEvent::ProcessExited);
                    return;
                }
                let result = smol::block_on(run_sdk_connection(
                    agent,
                    provider,
                    cwd,
                    mode,
                    model,
                    reasoning_effort,
                    service_tier,
                    context_window,
                    resume_session_id,
                    fork_context,
                    grok_title_home,
                    command_rx,
                    thread_events.clone(),
                ));
                if let Err(error) = result {
                    let stderr = super::support::provider_stderr_error(stderr_lines.lock().clone());
                    let detail = stderr.unwrap_or_else(|| error.to_string());
                    let message = if provider == ProviderKind::Antigravity
                        && detail.contains("Authentication required")
                    {
                        format!(
                            "{provider_name}: {detail} (run `agy` or `agy acp --login` to sign in)"
                        )
                    } else {
                        format!("{provider_name}: {detail}")
                    };
                    let _ = thread_events.send(DriverEvent::Error(message));
                }
                let _ = thread_events.send(DriverEvent::ProcessExited);
            })
            .with_context(|| format!("failed to start {provider_name} ACP runtime"))?;

        Ok(Self {
            commands,
            supports_steer: provider.supports_steering(),
            mode,
            computer_use,
        })
    }
}

fn sdk_agent(
    binary: &Path,
    cwd: &Path,
    mut launch: AcpLaunch,
    computer_use: Option<&super::support::HeadlessComputerUseConfig>,
    stderr_lines: Arc<Mutex<Vec<String>>>,
) -> anyhow::Result<AcpAgent> {
    let provider_environment = crate::command_env::provider_environment(binary);
    let binary = binary
        .to_str()
        .ok_or_else(|| anyhow!("the ACP executable path is not valid UTF-8"))?;
    let cwd = cwd
        .to_str()
        .ok_or_else(|| anyhow!("the ACP working directory is not valid UTF-8"))?;
    let (computer_args, computer_env) =
        super::support::grok_computer_use_launch_configuration(computer_use);
    launch.args.extend(computer_args);
    let mut environment = provider_environment
        .into_iter()
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect::<Vec<_>>();
    environment.append(&mut launch.env);
    environment.extend(computer_env);

    // `AcpAgentConfig` deliberately contains only argv and environment. macOS
    // `env -C` supplies the session cwd without a shell, preserving exact
    // argument boundaries and the SDK's process-group lifecycle management.
    let mut args = vec!["-C".to_owned(), cwd.to_owned(), binary.to_owned()];
    args.extend(launch.args);
    let config = AcpAgentConfig::new("/usr/bin/env")
        .args(args)
        .envs(environment);
    Ok(AcpAgent::new(config).with_debug(move |line, direction| {
        if direction != LineDirection::Stderr || line.trim().is_empty() {
            return;
        }
        let mut lines = stderr_lines.lock();
        if lines.len() == 128 {
            lines.remove(0);
        }
        lines.push(line.to_owned());
    }))
}

/// Builds a short-lived ACP process for session discovery or history replay.
///
/// Catalog work runs on the daemon request thread, never a render path. It
/// intentionally shares the production launch contract so provider argv and
/// environment quirks cannot drift between a resumed task and the picker that
/// discovered it.
pub(crate) fn catalog_agent(
    provider: ProviderKind,
    binary: &Path,
    cwd: &Path,
) -> anyhow::Result<AcpAgent> {
    let launch = launch_for(provider, RuntimeMode::Ask, None)?;
    sdk_agent(binary, cwd, launch, None, Arc::new(Mutex::new(Vec::new())))
}

type PermissionResponder = Responder<RequestPermissionResponse>;
type PendingPermissions = Arc<Mutex<HashMap<String, PermissionResponder>>>;

#[derive(Clone, Copy)]
enum AcpUserInputKind {
    Cursor,
    Xai,
}

struct PendingAcpUserInput {
    kind: AcpUserInputKind,
    params: Value,
    responder: Responder<Value>,
}

type PendingAcpUserInputs = Arc<Mutex<HashMap<String, PendingAcpUserInput>>>;

#[derive(Default)]
struct PendingPrompts {
    requests: Vec<PendingPrompt>,
    // A steer may settle either before or after the prompt it joins.
    primary: Option<agent_client_protocol::Result<PromptResponse>>,
}

struct PendingPrompt {
    request_id: RequestId,
    extension_id: Option<String>,
    session_id: String,
    steer: Option<String>,
}

impl PendingPrompts {
    fn is_empty(&self) -> bool {
        self.requests.is_empty()
    }

    fn remove(&mut self, request_id: &RequestId) -> Option<PendingPrompt> {
        let index = self
            .requests
            .iter()
            .position(|prompt| &prompt.request_id == request_id)?;
        Some(self.requests.remove(index))
    }

    fn settle(
        &mut self,
        request_id: &RequestId,
        result: agent_client_protocol::Result<PromptResponse>,
        events: &impl DriverEventSink,
    ) -> Option<agent_client_protocol::Result<PromptResponse>> {
        let prompt = self.remove(request_id)?;
        if let Some(message) = prompt.steer {
            // An RPC id only confirms local registration. Only definite
            // refusals may be queued again without duplicating user input.
            let event = match result {
                Ok(response) if response.stop_reason == StopReason::Cancelled => {
                    DriverEvent::SteerUnconfirmed {
                        message,
                        reason: "ACP prompt was cancelled".into(),
                    }
                }
                Ok(_) => DriverEvent::SteerAccepted { message },
                Err(error)
                    if matches!(error.code.value(), -32600 | -32601 | -32602)
                        || error.message.eq_ignore_ascii_case("busy")
                        || error.data.as_ref().and_then(|data| field(data, "code"))
                            == Some("turn.agent_busy") =>
                {
                    DriverEvent::SteerRejected {
                        message,
                        reason: error.to_string(),
                    }
                }
                Err(error) => DriverEvent::SteerUnconfirmed {
                    message,
                    reason: error.to_string(),
                },
            };
            let _ = events.send(event);
        } else {
            self.primary = Some(result);
        }
        if self.is_empty() {
            self.primary.take()
        } else {
            None
        }
    }
}

type PendingPromptRequests = Arc<Mutex<PendingPrompts>>;

#[allow(clippy::too_many_arguments)]
async fn run_sdk_connection(
    agent: AcpAgent,
    provider: ProviderKind,
    cwd: std::path::PathBuf,
    mode: RuntimeMode,
    model: Option<String>,
    reasoning_effort: Option<String>,
    service_tier: Option<String>,
    context_window: Option<String>,
    resume_session_id: Option<String>,
    fork_context: Option<String>,
    grok_title_home: Option<std::path::PathBuf>,
    commands: smol::channel::Receiver<CommandMessage>,
    events: DriverEventSender,
) -> agent_client_protocol::Result<()> {
    let suppress_session_updates = Arc::new(AtomicBool::new(false));
    let stream_state = Arc::new(Mutex::new(AcpStreamState {
        root_id: resume_session_id.clone(),
        resume_updates: resume_session_id.as_ref().map(|_| Vec::new()),
        ..Default::default()
    }));
    let pending_permissions: PendingPermissions = Arc::new(Mutex::new(HashMap::new()));
    let pending_user_inputs: PendingAcpUserInputs = Arc::new(Mutex::new(HashMap::new()));
    let prompt_requests = Arc::new(Mutex::new(PendingPrompts::default()));
    let title_refresh = super::title_refresh::NativeTitleRefresh::default();

    Client
        .v1()
        .name("launcher")
        .on_receive_notification(
            {
                let events = events.clone();
                let suppress_session_updates = suppress_session_updates.clone();
                let stream_state = stream_state.clone();
                let prompt_requests = prompt_requests.clone();
                let grok_title_home = grok_title_home.clone();
                let title_refresh = title_refresh.clone();
                async move |notification: UntypedMessage, _connection| {
                    if notification.method() == "session/update" {
                        let (_, params) = notification.into_parts();
                        stream_state.lock().receive(
                            provider,
                            params,
                            suppress_session_updates.load(Ordering::Acquire),
                            &events,
                        )?;
                    } else if provider == ProviderKind::Grok && notification.method() == "_x.ai/session/prompt_complete" {
                        if let Some(session_id) = finish_xai_prompt_complete(
                            notification.params(),
                            &prompt_requests,
                            &events,
                        ) {
                            start_grok_title_refresh(
                                grok_title_home.as_deref(),
                                &session_id,
                                &title_refresh,
                                events.clone(),
                            );
                        }
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            {
                let events = events.clone();
                let pending_permissions = pending_permissions.clone();
                let stream_state = stream_state.clone();
                let suppress_session_updates = suppress_session_updates.clone();
                async move |request: RequestPermissionRequest,
                            responder: PermissionResponder,
                            _connection| {
                    if suppress_session_updates.load(Ordering::Acquire)
                        || !stream_state
                            .lock()
                            .accepts_interaction(&request.session_id.to_string())
                    {
                        return responder.respond(RequestPermissionResponse::new(
                            RequestPermissionOutcome::Cancelled,
                        ));
                    }
                    handle_permission_request(
                        request,
                        responder,
                        provider,
                        mode,
                        &pending_permissions,
                        &events,
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let events = events.clone();
                let pending = pending_user_inputs.clone();
                let stream_state = stream_state.clone();
                let suppress_session_updates = suppress_session_updates.clone();
                async move |request: UntypedMessage, responder, _connection| {
                    let kind = match request.method() {
                        "cursor/ask_question" => AcpUserInputKind::Cursor,
                        "_x.ai/ask_user_question" | "x.ai/ask_user_question" => {
                            AcpUserInputKind::Xai
                        }
                        _ => {
                            return Ok(Handled::No {
                                message: (request, responder),
                                retry: false,
                            });
                        }
                    };
                    let request_id = responder.id().to_string();
                    let params = match kind {
                        AcpUserInputKind::Cursor => request.params().clone(),
                        AcpUserInputKind::Xai => {
                            unwrap_xai_question_params(request.params()).clone()
                        }
                    };
                    // Both extensions may omit the session on the root.
                    // An explicit owner, including an outer xAI wrapper, must
                    // belong to this live driver.
                    if suppress_session_updates.load(Ordering::Acquire)
                        || !stream_state.lock().accepts_question(request.params(), &params)
                    {
                        responder.respond(cancelled_user_input_response(kind))?;
                        return Ok(Handled::Yes);
                    }
                    let questions = match kind {
                        AcpUserInputKind::Cursor => cursor_user_input_questions(&params),
                        AcpUserInputKind::Xai => xai_user_input_questions(&params),
                    };
                    if questions.is_empty() {
                        responder.respond(cancelled_user_input_response(kind))?;
                        return Ok(Handled::Yes);
                    }
                    pending.lock().insert(
                        request_id.clone(),
                        PendingAcpUserInput {
                            kind,
                            params,
                            responder,
                        },
                    );
                    if events
                        .send(DriverEvent::UserInputRequested {
                            request_id: request_id.clone(),
                            questions,
                        })
                        .is_err()
                        && let Some(pending) = pending.lock().remove(&request_id)
                    {
                        let _ = pending
                            .responder
                            .respond(cancelled_user_input_response(pending.kind));
                    }
                    Ok(Handled::Yes)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(agent, async move |connection: ConnectionTo<Agent>| {
            // Only the live client can consume child traffic. Catalog probes
            // and history imports must keep their original capabilities.
            let initialize = connection
                .send_request(live_initialize_request(provider))
                .block_task()
                .await?;
            let (session_id, modes, config_options) = establish_session(
                &connection,
                &initialize,
                resume_session_id.as_deref(),
                &cwd,
                &suppress_session_updates,
                &stream_state,
            )
            .await?;

            stream_state
                .lock()
                .attach(provider, session_id.to_string(), &events)?;
            if provider == ProviderKind::Grok {
                probe_grok_child_cancel(&connection, stream_state.clone());
            }
            let target = desired_access_mode(provider, modes.as_ref(), mode);
            let effective = effective_access_mode(provider, modes.as_ref(), target.as_ref(), mode)?;
            if let Some(mode_id) = target {
                connection
                    .send_request(SetSessionModeRequest::new(session_id.clone(), mode_id))
                    .block_task()
                    .await
                    .map_err(|error| {
                        agent_client_protocol::Error::new(
                            error.code,
                            format!("ACP session/set_mode failed: {error}"),
                        )
                    })?;
            }
            let native_session_id = session_id.to_string();
            let mut config_options = config_options.unwrap_or_default();
            let mut current_model = model;
            let mut current_effort = reasoning_effort;
            let mut current_tier = service_tier;
            let mut current_window = context_window;
            apply_model(
                &connection,
                provider,
                &session_id,
                &mut config_options,
                current_model.as_deref(),
                current_effort.as_deref(),
                current_tier.as_deref(),
                current_window.as_deref(),
                false,
            )
            .await
            .map_err(|error| {
                agent_client_protocol::Error::new(
                    error.code,
                    tr!("errors.select_model", error = error),
                )
            })?;
            // Connected replaces a pending branch seed in durable storage.
            // Keep it intact when a rejected initial model prevents prompting.
            let _ = events.send(DriverEvent::Connected {
                provider_cursor: Some(ProviderResumeCursor::from_session_id(
                    provider,
                    native_session_id.clone(),
                )),
            });

            if effective != mode {
                let _ = events.send(DriverEvent::AccessModeAdjusted {
                    requested: mode,
                    effective,
                });
            }
            let mut settings_known = true;
            let mut fork_context = fork_context;

            while let Ok(command) = commands.recv().await {
                match command {
                    CommandMessage::Prompt(text) => {
                        {
                            let mut state = stream_state.lock();
                            state.delegations.clear();
                            state.kimi_headers.clear();
                            state.fx_calls.clear();
                            state.grok_spawns.clear();
                            // Standard children can be reused. Grok IDs instead
                            // identify individual runs, including detached ones.
                            state
                                .children
                                .retain(|_, c| !c.grok || c.item.status.is_live());
                        }
                        let text = fork_context
                            .take()
                            .map(|context| {
                                crate::cursor_session::prompt_with_fork_context(&context, &text)
                            })
                            .unwrap_or(text);
                        let _ = events.send(DriverEvent::TurnStarted);
                        if let Err(error) = send_prompt(
                            &connection,
                            &session_id,
                            text,
                            false,
                            &prompt_requests,
                            &events,
                            provider,
                            &native_session_id,
                            grok_title_home.clone(),
                            title_refresh.clone(),
                            stream_state.clone(),
                        ) {
                            let _ = events.send(DriverEvent::Error(error.to_string()));
                            let _ = events.send(DriverEvent::TurnFinished {
                                success: false,
                                summary: None,
                            });
                        }
                    }
                    CommandMessage::Steer(text) => {
                        // Older clients can dispatch a steer directly, even
                        // when the current catalog says to queue it.
                        if !provider.supports_steering() {
                            let _ = events.send(DriverEvent::SteerRejected {
                                message: text,
                                reason: format!("{} does not support steering.", provider.display_name()),
                            });
                            continue;
                        }
                        if prompt_requests.lock().is_empty() {
                            let _ = events.send(DriverEvent::SteerRejected {
                                message: text,
                                reason: format!(
                                    "{} has no active turn to steer.",
                                    provider.display_name()
                                ),
                            });
                            continue;
                        }
                        if let Err(error) = send_prompt(
                            &connection,
                            &session_id,
                            text.clone(),
                            true,
                            &prompt_requests,
                            &events,
                            provider,
                            &native_session_id,
                            grok_title_home.clone(),
                            title_refresh.clone(),
                            stream_state.clone(),
                        ) {
                            let _ = events.send(DriverEvent::SteerUnconfirmed {
                                message: text,
                                reason: error.to_string(),
                            });
                        }
                    }
                    CommandMessage::StopChild { key, control_id } => {
                        if let Err(error) =
                            stop_acp_child(&connection, &stream_state, &events, &key, &control_id)
                        {
                            subagent::stop_failed(&events, key, control_id, error);
                        }
                    }
                    CommandMessage::Cancel => {
                        let _ = connection
                            .send_notification(CancelNotification::new(session_id.clone()));
                        cancel_pending_permissions(&pending_permissions);
                        cancel_pending_user_inputs(&pending_user_inputs);
                    }
                    CommandMessage::Respond {
                        request_id,
                        option_id,
                    } => {
                        if let Some(responder) = pending_permissions.lock().remove(&request_id) {
                            let _ = responder.respond(RequestPermissionResponse::new(
                                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                                    option_id,
                                )),
                            ));
                        }
                    }
                    CommandMessage::RespondUserInput {
                        request_id,
                        answers,
                    } => {
                        if let Some(pending) = pending_user_inputs.lock().remove(&request_id) {
                            let response = match pending.kind {
                                AcpUserInputKind::Cursor => {
                                    cursor_user_input_response(&pending.params, &answers)
                                }
                                AcpUserInputKind::Xai => {
                                    xai_user_input_response(&pending.params, &answers)
                                }
                            };
                            let _ = pending.responder.respond(response);
                        }
                    }
                    CommandMessage::Options(options, ack) => {
                        let unchanged = settings_known && options.model == current_model
                            && options.reasoning_effort == current_effort
                            && options.service_tier == current_tier
                            && options.context_window == current_window;
                        let applied = unchanged
                            || (options.model.is_some()
                                // An omitted value on the same model does not reset a
                                // previous explicit setting on the live ACP session.
                                && (options.model != current_model
                                    || ((options.reasoning_effort.is_some() || current_effort.is_none())
                                        && (options.service_tier.is_some() || current_tier.is_none())
                                        && (options.context_window.is_some() || current_window.is_none())))
                                && (provider == ProviderKind::Cursor
                                    || (options.service_tier == current_tier
                                        && options.context_window == current_window))
                                && (provider != ProviderKind::Fx
                                    || options.reasoning_effort == current_effort)
                                && apply_model(
                                    &connection,
                                    provider,
                                    &session_id,
                                    &mut config_options,
                                    options.model.as_deref(),
                                    options.reasoning_effort.as_deref(),
                                    options.service_tier.as_deref(),
                                    options.context_window.as_deref(),
                                    true,
                                )
                                .await
                                .is_ok());
                        // A multi-step request can fail after changing the base model.
                        // Do not acknowledge a subsequent rollback from cached values.
                        settings_known = applied;
                        if applied {
                            current_model = options.model;
                            current_effort = options.reasoning_effort;
                            current_tier = options.service_tier;
                            current_window = options.context_window;
                        }
                        let _ = ack.send(applied);
                        if applied && effective != mode {
                            let _ = events.send(DriverEvent::AccessModeAdjusted {
                                requested: mode,
                                effective,
                            });
                        }
                    }
                    CommandMessage::Shutdown => break,
                }
            }
            cancel_pending_permissions(&pending_permissions);
            cancel_pending_user_inputs(&pending_user_inputs);
            Ok(())
        })
        .await
}

fn live_initialize_request(
    provider: ProviderKind,
) -> agent_client_protocol::v1::schema::InitializeRequest {
    let mut request = crate::acp_session::initialize_request(Some(provider));
    request.client_capabilities.subagents = Some(Default::default());
    if provider == ProviderKind::Cursor {
        // Cursor 2026.11's ACP parser strips the standard capability. Its
        // legacy sessionCapabilities.subagents requires the _meta opt-in.
        request
            .client_capabilities
            .meta
            .get_or_insert_with(Default::default)
            .insert("subagents".into(), json!({}));
    }
    request
}

async fn establish_session(
    connection: &ConnectionTo<Agent>,
    initialize: &InitializeResponse,
    resume_session_id: Option<&str>,
    cwd: &Path,
    suppress_session_updates: &AtomicBool,
    stream_state: &Mutex<AcpStreamState>,
) -> agent_client_protocol::Result<(
    SessionId,
    Option<SessionModeState>,
    Option<Vec<SessionConfigOption>>,
)> {
    if let Some(existing) = resume_session_id {
        let mut failure = agent_client_protocol::Error::new(
            -32601,
            "Agent supports neither session/resume nor session/load",
        );
        if initialize
            .agent_capabilities
            .session_capabilities
            .resume
            .is_some()
        {
            match connection
                .send_request(ResumeSessionRequest::new(existing.to_owned(), cwd))
                .block_task()
                .await
            {
                Ok(response) => {
                    return Ok((
                        SessionId::new(existing.to_owned()),
                        response.modes,
                        response.config_options,
                    ));
                }
                Err(error) => failure = error,
            }
        }

        // A failed resume must not grant control of any reported children.
        stream_state.lock().resume_updates = None;
        if initialize.agent_capabilities.load_session {
            suppress_session_updates.store(true, Ordering::Release);
            let response = connection
                .send_request(LoadSessionRequest::new(existing.to_owned(), cwd))
                .block_task()
                .await;
            suppress_session_updates.store(false, Ordering::Release);
            match response {
                Ok(response) => {
                    return Ok((
                        SessionId::new(existing.to_owned()),
                        response.modes,
                        response.config_options,
                    ));
                }
                Err(error) => failure = error,
            }
        }
        // Never replace an existing cursor with an unrelated, empty session.
        return Err(agent_client_protocol::Error::new(
            failure.code,
            format!("Cannot restore ACP session: {failure}"),
        ));
    }

    let response = connection
        .send_request(NewSessionRequest::new(cwd))
        .block_task()
        .await?;
    Ok((response.session_id, response.modes, response.config_options))
}

// Some ACP peers advertise modes but cannot provide the requested policy.
// Validate the selected (or already active) native mode before connecting.
fn effective_access_mode(
    provider: ProviderKind,
    modes: Option<&SessionModeState>,
    target: Option<&SessionModeId>,
    requested: RuntimeMode,
) -> agent_client_protocol::Result<RuntimeMode> {
    let Some(modes) = modes else {
        return Ok(requested);
    };
    let selected = target
        .unwrap_or(&modes.current_mode_id)
        .to_string()
        .to_ascii_lowercase();
    let expected = match (provider, requested) {
        (ProviderKind::Fx, RuntimeMode::Ask | RuntimeMode::AutoAcceptEdits) => "ask",
        (ProviderKind::Fx, _) => "code",
        (ProviderKind::Antigravity, RuntimeMode::Ask) => "default",
        (ProviderKind::Antigravity, RuntimeMode::AutoAcceptEdits) => "accept-edits",
        (ProviderKind::Antigravity, RuntimeMode::Auto) if selected == "accept-edits" => {
            return Ok(RuntimeMode::AutoAcceptEdits);
        }
        (ProviderKind::Antigravity, RuntimeMode::Auto) => "auto",
        // Antigravity full access is established by the launch flag.
        _ => return Ok(requested),
    };
    if selected != expected {
        return Err(agent_client_protocol::Error::new(
            -32602,
            format!("ACP mode {expected} unavailable; session is in {selected}"),
        ));
    }
    Ok(requested)
}

fn desired_access_mode(
    provider: ProviderKind,
    modes: Option<&SessionModeState>,
    mode: RuntimeMode,
) -> Option<SessionModeId> {
    let modes = modes?;
    let desired = if provider == ProviderKind::Antigravity {
        let desired = match mode {
            RuntimeMode::Ask => "default",
            RuntimeMode::AutoAcceptEdits => "accept-edits",
            RuntimeMode::Auto | RuntimeMode::FullAccess => "auto",
        };
        modes
            .available_modes
            .iter()
            .find(|candidate| candidate.id.to_string().eq_ignore_ascii_case(desired))
            .or_else(|| {
                // On hosts without a terminal sandbox, `agy` omits `auto`.
                // Fall back to `accept-edits` rather than silently failing.
                (desired == "auto")
                    .then(|| {
                        modes.available_modes.iter().find(|candidate| {
                            candidate
                                .id
                                .to_string()
                                .eq_ignore_ascii_case("accept-edits")
                        })
                    })
                    .flatten()
            })?
            .id
            .clone()
    } else if provider == ProviderKind::Fx {
        let desired = if matches!(mode, RuntimeMode::Ask | RuntimeMode::AutoAcceptEdits) {
            "ask"
        } else {
            "code"
        };
        modes
            .available_modes
            .iter()
            .find(|mode| mode.id.to_string().eq_ignore_ascii_case(desired))?
            .id
            .clone()
    } else {
        // Sessions created before the interaction toggle was removed may
        // retain the provider's read-only mode. Return only those sessions to
        // the provider's ordinary execution mode; otherwise leave externally
        // selected native modes untouched.
        if !modes
            .current_mode_id
            .to_string()
            .eq_ignore_ascii_case("plan")
        {
            return None;
        }
        modes
            .available_modes
            .iter()
            .find(|mode| {
                let id = mode.id.to_string();
                id.eq_ignore_ascii_case("agent") || id.eq_ignore_ascii_case("default")
            })?
            .id
            .clone()
    };
    (modes.current_mode_id != desired).then_some(desired)
}

/// Which session config option carries reasoning effort. ACP leaves the id to
/// the agent: Antigravity exposes `thought_level`, Kimi Code exposes it as its
/// `thinking` level, while the other agents Launcher drives keep it on `mode`.
/// Grok does not use this path: its effort rides on `session/set_model` as
/// `_meta.reasoningEffort`.
fn reasoning_effort_config_id(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::Antigravity => "thought_level",
        ProviderKind::Kimi => "thinking",
        _ => "mode",
    }
}

fn session_config_select_values(option: &SessionConfigOption) -> Vec<&str> {
    let SessionConfigKind::Select(select) = &option.kind else {
        return Vec::new();
    };
    match &select.options {
        SessionConfigSelectOptions::Ungrouped(options) => options
            .iter()
            .map(|option| option.value.0.as_ref())
            .collect(),
        SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|group| group.options.iter())
            .map(|option| option.value.0.as_ref())
            .collect(),
        _ => Vec::new(),
    }
}

fn cursor_model_selection(
    option: &SessionConfigOption,
    requested: &str,
) -> Option<CursorModelSelection> {
    resolve_cursor_model(session_config_select_values(option), requested)
}

fn cursor_option_id(option: &SessionConfigOption) -> String {
    option.id.to_string().to_ascii_lowercase()
}

fn cursor_option_name(option: &SessionConfigOption) -> String {
    option.name.to_ascii_lowercase()
}

fn is_cursor_thinking_option(option: &SessionConfigOption) -> bool {
    option.category == Some(SessionConfigOptionCategory::ModelConfig) && {
        let id = cursor_option_id(option);
        let name = cursor_option_name(option);
        id == "thinking" || name.contains("thinking")
    }
}

fn is_cursor_fast_option(option: &SessionConfigOption) -> bool {
    option.category == Some(SessionConfigOptionCategory::ModelConfig) && {
        let id = cursor_option_id(option);
        let name = cursor_option_name(option);
        id == "fast" || name == "fast" || name.contains("fast mode")
    }
}

fn is_cursor_context_option(option: &SessionConfigOption) -> bool {
    option.category == Some(SessionConfigOptionCategory::ModelConfig) && {
        let id = cursor_option_id(option);
        let name = cursor_option_name(option);
        id == "context" || id == "context_size" || name.contains("context")
    }
}

fn is_cursor_effort_option(option: &SessionConfigOption) -> bool {
    if !matches!(option.kind, SessionConfigKind::Select(_)) {
        return false;
    }
    let id = cursor_option_id(option);
    let name = cursor_option_name(option);
    id == "effort"
        || id == "reasoning"
        || name == "effort"
        || name == "reasoning"
        || name.contains("effort")
        || name.contains("reasoning")
}

fn find_cursor_effort_option(options: &[SessionConfigOption]) -> Option<&SessionConfigOption> {
    let candidates: Vec<&SessionConfigOption> = options
        .iter()
        .filter(|option| is_cursor_effort_option(option))
        .collect();
    candidates
        .iter()
        .copied()
        .find(|option| {
            matches!(
                option.category.as_ref(),
                Some(SessionConfigOptionCategory::Other(value))
                    if value.eq_ignore_ascii_case("model_option")
            )
        })
        .or_else(|| {
            candidates
                .iter()
                .copied()
                .find(|option| option.id.to_string().eq_ignore_ascii_case("effort"))
        })
        .or_else(|| {
            candidates
                .iter()
                .copied()
                .find(|option| option.category == Some(SessionConfigOptionCategory::ThoughtLevel))
        })
        .or_else(|| candidates.first().copied())
}

fn cursor_matching_select_value<'a>(values: &[&'a str], requested: &str) -> Option<&'a str> {
    let normalized = normalize_cursor_reasoning_effort(requested);
    values
        .iter()
        .find(|value| normalize_cursor_reasoning_effort(value) == normalized)
        .copied()
}

fn cursor_desired_effort_value(
    option: &SessionConfigOption,
    selection: &CursorModelSelection,
    reasoning_effort: Option<&str>,
) -> Option<String> {
    let values = session_config_select_values(option);
    if let Some(effort) = reasoning_effort.filter(|effort| !effort.is_empty())
        && let Some(value) = cursor_matching_select_value(&values, effort)
    {
        return Some(value.to_owned());
    }
    if selection.suffix.contains("extra-high")
        && let Some(value) = values
            .iter()
            .find(|value| normalize_cursor_reasoning_effort(value) == "xhigh")
    {
        return Some((*value).to_owned());
    }
    values
        .iter()
        .find(|value| cursor_suffix_has(&selection.suffix, value))
        .map(|value| (*value).to_owned())
}

fn cursor_desired_thinking(
    selection: &CursorModelSelection,
    reasoning_effort: Option<&str>,
) -> Option<bool> {
    if let Some(effort) = reasoning_effort {
        return Some(normalize_cursor_reasoning_effort(effort) != "none");
    }
    cursor_suffix_has(&selection.suffix, "thinking").then_some(true)
}

fn cursor_desired_fast(
    selection: &CursorModelSelection,
    service_tier: Option<&str>,
) -> Option<bool> {
    match service_tier {
        Some("fast") => Some(true),
        Some(_) => Some(false),
        None if cursor_suffix_has(&selection.suffix, "fast") => Some(true),
        None => None,
    }
}

fn cursor_desired_context_value(
    option: &SessionConfigOption,
    context_window: Option<&str>,
) -> Option<String> {
    let requested = context_window.filter(|value| !value.is_empty())?;
    let values = session_config_select_values(option);
    let normalized = requested.replace(['_', ' '], "-");
    values
        .iter()
        .find(|value| {
            value.eq_ignore_ascii_case(requested)
                || value
                    .replace(['_', ' '], "-")
                    .eq_ignore_ascii_case(&normalized)
        })
        .map(|value| (*value).to_owned())
}

fn cursor_flag_request_value(
    option: &SessionConfigOption,
    enabled: bool,
) -> Option<SessionConfigOptionValue> {
    match &option.kind {
        SessionConfigKind::Boolean(_) => Some(SessionConfigOptionValue::boolean(enabled)),
        SessionConfigKind::Select(_) => {
            let value = if enabled { "true" } else { "false" };
            session_config_select_values(option)
                .contains(&value)
                .then(|| SessionConfigOptionValue::value_id(value))
        }
        _ => None,
    }
}

fn cursor_flag_matches(option: &SessionConfigOption, enabled: bool) -> bool {
    match &option.kind {
        SessionConfigKind::Boolean(boolean) => boolean.current_value == enabled,
        SessionConfigKind::Select(_) => {
            let value = if enabled { "true" } else { "false" };
            session_config_current_value(option) == Some(value)
        }
        _ => false,
    }
}

fn session_config_current_value(option: &SessionConfigOption) -> Option<&str> {
    let SessionConfigKind::Select(select) = &option.kind else {
        return None;
    };
    Some(select.current_value.0.as_ref())
}

// ACP returns the complete refreshed configuration after every setter.
// On a live change, an RPC success with the old value is not confirmation.
async fn apply_config(
    connection: &ConnectionTo<Agent>,
    request: SetSessionConfigOptionRequest,
    options: &mut Vec<SessionConfigOption>,
    hot: bool,
) -> agent_client_protocol::Result<()> {
    let id = request.config_id.clone();
    let value = request.value.clone();
    *options = connection
        .send_request(request)
        .block_task()
        .await?
        .config_options;
    if hot
        && !options.iter().any(|option| {
            option.id == id
                && match &option.kind {
                    SessionConfigKind::Boolean(flag) => value.as_bool() == Some(flag.current_value),
                    SessionConfigKind::Select(select) => {
                        value.as_value_id() == Some(&select.current_value)
                    }
                    _ => false,
                }
        })
    {
        return Err(agent_client_protocol::Error::new(
            -32602,
            format!("ACP did not confirm configuration {id}"),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn apply_cursor_variant_configs(
    connection: &ConnectionTo<Agent>,
    session_id: &SessionId,
    options: &mut Vec<SessionConfigOption>,
    selection: &CursorModelSelection,
    reasoning_effort: Option<&str>,
    service_tier: Option<&str>,
    context_window: Option<&str>,
    hot: bool,
) -> agent_client_protocol::Result<()> {
    // Thinking can reveal a thought-level option, so apply it first and use
    // each response's refreshed option set for the next selection.
    for target in ["thinking", "effort", "context", "fast"] {
        let Some(option) = (match target {
            "thinking" => options
                .iter()
                .find(|option| is_cursor_thinking_option(option)),
            "effort" => find_cursor_effort_option(options),
            "context" => options
                .iter()
                .find(|option| is_cursor_context_option(option)),
            "fast" => options.iter().find(|option| is_cursor_fast_option(option)),
            _ => None,
        })
        .cloned() else {
            continue;
        };
        let value = match target {
            "thinking" => {
                let Some(enabled) = cursor_desired_thinking(selection, reasoning_effort) else {
                    continue;
                };
                if cursor_flag_matches(&option, enabled) {
                    continue;
                }
                let Some(value) = cursor_flag_request_value(&option, enabled) else {
                    continue;
                };
                value
            }
            "effort" => {
                let Some(value) = cursor_desired_effort_value(&option, selection, reasoning_effort)
                else {
                    continue;
                };
                if session_config_current_value(&option) == Some(value.as_str()) {
                    continue;
                }
                SessionConfigOptionValue::value_id(value)
            }
            "context" => {
                let Some(value) = cursor_desired_context_value(&option, context_window) else {
                    continue;
                };
                if session_config_current_value(&option) == Some(value.as_str()) {
                    continue;
                }
                SessionConfigOptionValue::value_id(value)
            }
            "fast" => {
                let Some(enabled) = cursor_desired_fast(selection, service_tier) else {
                    continue;
                };
                if cursor_flag_matches(&option, enabled) {
                    continue;
                }
                let Some(value) = cursor_flag_request_value(&option, enabled) else {
                    continue;
                };
                value
            }
            _ => continue,
        };
        apply_config(
            connection,
            SetSessionConfigOptionRequest::new(session_id.clone(), option.id, value),
            options,
            hot,
        )
        .await?;
    }
    if hot {
        let unsupported = |setting| {
            agent_client_protocol::Error::new(-32602, format!("Cursor did not confirm {setting}"))
        };
        if let Some(requested) = reasoning_effort {
            let requested = normalize_cursor_reasoning_effort(requested);
            let effort = find_cursor_effort_option(options)
                .and_then(session_config_current_value)
                .map(normalize_cursor_reasoning_effort);
            let disabled = options
                .iter()
                .any(|o| is_cursor_thinking_option(o) && cursor_flag_matches(o, false));
            if (requested == "none" && !disabled && effort.as_ref() != Some(&requested))
                || (requested != "none" && (disabled || effort.as_ref() != Some(&requested)))
            {
                return Err(unsupported("reasoning effort"));
            }
        }
        if let Some(tier) = service_tier
            && (!matches!(tier, "default" | "fast")
                || !options
                    .iter()
                    .any(|o| is_cursor_fast_option(o) && cursor_flag_matches(o, tier == "fast")))
        {
            return Err(unsupported("service tier"));
        }
        if context_window.is_some()
            && !options.iter().any(|o| {
                is_cursor_context_option(o)
                    && cursor_desired_context_value(o, context_window).is_some_and(|value| {
                        session_config_current_value(o) == Some(value.as_str())
                    })
            })
        {
            return Err(unsupported("context window"));
        }
    }
    Ok(())
}

fn find_config_option(
    config_options: &[SessionConfigOption],
    category: SessionConfigOptionCategory,
) -> Option<&SessionConfigOption> {
    config_options
        .iter()
        .find(|option| option.category.as_ref() == Some(&category))
}

fn fx_model_option(config_options: &[SessionConfigOption]) -> Option<&SessionConfigOption> {
    config_options.iter().find(|option| {
        option.category == Some(SessionConfigOptionCategory::Model)
            && option.id.to_string().eq_ignore_ascii_case("model")
    })
}

fn fx_model_provider_switch<'a>(
    config_options: &'a [SessionConfigOption],
    model: &str,
) -> Option<(&'a SessionConfigOption, &'static str)> {
    if fx_model_option(config_options)
        .is_some_and(|option| session_config_select_values(option).contains(&model))
    {
        return None;
    }
    // Fx scopes model options to the selected account route. AI Gateway IDs
    // are provider/model pairs, while subscription IDs are flat. Selecting the
    // Gateway route returns a refreshed model option that contains these IDs.
    if !model.contains('/') {
        return None;
    }
    let provider = config_options.iter().find(|option| {
        option.category == Some(SessionConfigOptionCategory::Model)
            && option.id.to_string().eq_ignore_ascii_case("provider")
    })?;
    (session_config_current_value(provider) != Some("gateway")
        && session_config_select_values(provider).contains(&"gateway"))
    .then_some((provider, "gateway"))
}

fn antigravity_model_and_effort<'a>(
    option: &'a SessionConfigOption,
    requested: &'a str,
) -> Option<(&'a str, Option<&'static str>)> {
    let values = session_config_select_values(option);
    if let Some(matched) = values
        .iter()
        .find(|value| value.eq_ignore_ascii_case(requested))
    {
        return Some((matched, None));
    }
    for (suffix, effort) in [
        ("-xhigh", "xhigh"),
        ("-medium", "medium"),
        ("-high", "high"),
        ("-low", "low"),
        ("-max", "max"),
    ] {
        if let Some(base) = requested.strip_suffix(suffix)
            && let Some(matched) = values.iter().find(|value| value.eq_ignore_ascii_case(base))
        {
            return Some((matched, Some(effort)));
        }
    }
    None
}

fn find_antigravity_thought_option(
    options: &[SessionConfigOption],
) -> Option<&SessionConfigOption> {
    options
        .iter()
        .find(|option| option.category == Some(SessionConfigOptionCategory::ThoughtLevel))
        .or_else(|| {
            options
                .iter()
                .find(|option| option.id.to_string().eq_ignore_ascii_case("thought_level"))
        })
}

fn set_model_params(
    session_id: &SessionId,
    model: &str,
    reasoning_effort: Option<&str>,
    provider: ProviderKind,
) -> serde_json::Value {
    let mut params = json!({"sessionId": session_id, "modelId": model});
    if provider == ProviderKind::Grok
        && let Some(effort) = reasoning_effort.filter(|effort| !effort.is_empty())
    {
        params["_meta"] = json!({"reasoningEffort": effort});
    }
    params
}

#[allow(clippy::too_many_arguments)]
async fn apply_model(
    connection: &ConnectionTo<Agent>,
    provider: ProviderKind,
    session_id: &SessionId,
    config_options: &mut Vec<SessionConfigOption>,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
    service_tier: Option<&str>,
    context_window: Option<&str>,
    hot: bool,
) -> agent_client_protocol::Result<()> {
    let Some(model) = model else {
        return Ok(());
    };
    let model_option = find_config_option(config_options, SessionConfigOptionCategory::Model);
    if provider == ProviderKind::Cursor
        && let Some(option) = model_option
        && let Some(selection) = cursor_model_selection(option, model)
    {
        apply_config(
            connection,
            SetSessionConfigOptionRequest::new(
                session_id.clone(),
                option.id.clone(),
                selection.value.as_str(),
            ),
            config_options,
            hot,
        )
        .await?;
        return apply_cursor_variant_configs(
            connection,
            session_id,
            config_options,
            &selection,
            reasoning_effort,
            service_tier,
            context_window,
            hot,
        )
        .await;
    }

    if provider == ProviderKind::Antigravity
        && let Some(option) = model_option
        && let Some((base_model, suffix_effort)) = antigravity_model_and_effort(option, model)
    {
        apply_config(
            connection,
            SetSessionConfigOptionRequest::new(session_id.clone(), option.id.clone(), base_model),
            config_options,
            hot,
        )
        .await?;
        if let Some(effort) = reasoning_effort.filter(|s| !s.is_empty()).or(suffix_effort) {
            if let Some(thought_option) = find_antigravity_thought_option(config_options)
                && let Some(value) = session_config_select_values(thought_option)
                    .into_iter()
                    .find(|value| value.eq_ignore_ascii_case(effort))
            {
                if session_config_current_value(thought_option) != Some(value) {
                    apply_config(
                        connection,
                        SetSessionConfigOptionRequest::new(
                            session_id.clone(),
                            thought_option.id.clone(),
                            value,
                        ),
                        config_options,
                        hot,
                    )
                    .await?;
                }
            } else if hot {
                return Err(agent_client_protocol::Error::new(
                    -32602,
                    "Unsupported thought level",
                ));
            }
        }
        return Ok(());
    }

    if provider == ProviderKind::Fx {
        if let Some((provider_option, value)) = fx_model_provider_switch(config_options, model) {
            apply_config(
                connection,
                SetSessionConfigOptionRequest::new(
                    session_id.clone(),
                    provider_option.id.clone(),
                    value,
                ),
                config_options,
                hot,
            )
            .await?;
        }
        let option = fx_model_option(config_options).ok_or_else(|| {
            agent_client_protocol::Error::new(
                -32602,
                "Fx did not advertise its model configuration",
            )
        })?;
        if !session_config_select_values(option).contains(&model) {
            return Err(agent_client_protocol::Error::new(
                -32602,
                format!("Fx did not advertise model {model}"),
            ));
        }
        apply_config(
            connection,
            SetSessionConfigOptionRequest::new(session_id.clone(), option.id.clone(), model),
            config_options,
            hot,
        )
        .await?;
        return Ok(());
    }

    if hot
        && provider == ProviderKind::Cursor
        && (service_tier.is_some() || context_window.is_some())
    {
        return Err(agent_client_protocol::Error::new(
            -32602,
            "Cursor did not advertise model options",
        ));
    }
    // Grok, Kimi, and agents without model config retain the legacy request.
    let request = UntypedMessage::new(
        "session/set_model",
        set_model_params(session_id, model, reasoning_effort, provider),
    )?;
    connection.send_request(request).block_task().await?;
    if provider != ProviderKind::Grok
        && let Some(effort) = reasoning_effort
    {
        // Legacy agents without an effort extension can still launch. They
        // must not acknowledge a live change they could not apply.
        let result = apply_config(
            connection,
            SetSessionConfigOptionRequest::new(
                session_id.clone(),
                reasoning_effort_config_id(provider),
                effort,
            ),
            config_options,
            hot,
        )
        .await;
        if hot {
            result?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn send_prompt(
    connection: &ConnectionTo<Agent>,
    session_id: &SessionId,
    text: String,
    steering: bool,
    prompt_requests: &PendingPromptRequests,
    events: &DriverEventSender,
    provider: ProviderKind,
    native_session_id: &str,
    grok_title_home: Option<std::path::PathBuf>,
    title_refresh: super::title_refresh::NativeTitleRefresh,
    stream_state: Arc<Mutex<AcpStreamState>>,
) -> agent_client_protocol::Result<()> {
    if !steering {
        stream_state.lock().produced_content = false;
    }
    // Read before the turn runs, so the failure lookup cannot mistake an
    // earlier turn's record for this one's.
    let wire_offset = (provider == ProviderKind::Kimi)
        .then(|| crate::kimi_session::wire_offset(native_session_id));
    let extension_id =
        (provider == ProviderKind::Grok).then(|| format!("launcher-{}", uuid::Uuid::new_v4()));
    let steer = steering.then(|| text.clone());
    let mut request = PromptRequest::new(
        session_id.clone(),
        vec![ContentBlock::Text(TextContent::new(text))],
    );
    if let Some(extension_id) = extension_id.as_ref() {
        let mut meta = serde_json::Map::new();
        meta.insert("promptId".into(), Value::String(extension_id.clone()));
        meta.insert("requestId".into(), Value::String(extension_id.clone()));
        request = request.meta(meta);
    }
    let sent = connection.send_request(request);
    let request_id = sent.id().clone();
    prompt_requests.lock().requests.push(PendingPrompt {
        request_id: request_id.clone(),
        extension_id,
        session_id: native_session_id.to_owned(),
        steer,
    });
    let callback_request_id = request_id.clone();
    let callback_requests = prompt_requests.clone();
    let callback_events = events.clone();
    let native_session_id = native_session_id.to_owned();
    let registered = sent.on_receiving_result(async move |result| {
        let result =
            callback_requests
                .lock()
                .settle(&callback_request_id, result, &callback_events);
        if let Some(result) = result {
            // Only an empty turn pays for this lookup, so a healthy turn never
            // waits on Kimi's records.
            let native_failure = wire_offset
                .filter(|_| !stream_state.lock().produced_content)
                .and_then(|offset| crate::kimi_session::turn_failure(&native_session_id, offset));
            let success = finish_prompt(result, native_failure, &callback_events);
            if provider == ProviderKind::Grok && success {
                start_grok_title_refresh(
                    grok_title_home.as_deref(),
                    &native_session_id,
                    &title_refresh,
                    callback_events,
                );
            }
        }
        Ok(())
    });
    if registered.is_err() {
        prompt_requests.lock().remove(&request_id);
    }
    registered
}

fn finish_xai_prompt_complete(
    params: &Value,
    prompt_requests: &Mutex<PendingPrompts>,
    events: &DriverEventSender,
) -> Option<String> {
    let session_id = params.get("sessionId").and_then(Value::as_str)?;
    let prompt_id = params
        .get("promptId")
        .or_else(|| params.get("requestId"))
        .and_then(Value::as_str);
    let mut pending = prompt_requests.lock();
    // An unlabelled extension can be a late echo of the primary RPC even
    // when the steer is now the only request in flight.
    if prompt_id.is_none()
        && !matches!(pending.requests.as_slice(), [prompt] if prompt.steer.is_none())
    {
        return None;
    }
    let request_id = pending
        .requests
        .iter()
        .find(|prompt| {
            prompt.session_id == session_id
                && prompt.extension_id.is_some()
                && prompt_id.is_none_or(|id| prompt.extension_id.as_deref() == Some(id))
        })?
        .request_id
        .clone();
    let stop_reason = match params.get("stopReason").and_then(Value::as_str) {
        Some("cancelled") => StopReason::Cancelled,
        Some("max_tokens") => StopReason::MaxTokens,
        Some("max_turn_requests") => StopReason::MaxTurnRequests,
        Some("refusal") => StopReason::Refusal,
        _ => StopReason::EndTurn,
    };
    let primary = pending.settle(&request_id, Ok(PromptResponse::new(stop_reason)), events)?;
    drop(pending);
    finish_prompt(primary, None, events).then(|| session_id.to_owned())
}

fn start_grok_title_refresh(
    grok_title_home: Option<&Path>,
    native_session_id: &str,
    title_refresh: &super::title_refresh::NativeTitleRefresh,
    events: DriverEventSender,
) {
    let grok_title_home = grok_title_home.map(ToOwned::to_owned);
    let native_session_id = native_session_id.to_owned();
    title_refresh.start(
        "launcher-grok-title",
        vec![
            Duration::ZERO,
            Duration::from_millis(250),
            Duration::from_millis(750),
            Duration::from_millis(1_500),
            Duration::from_secs(3),
            Duration::from_secs(5),
            Duration::from_millis(7_500),
            Duration::from_secs(10),
        ],
        events,
        move || match grok_title_home.as_deref() {
            Some(home) => crate::grok_session::generated_title_in(home, &native_session_id),
            None => crate::grok_session::generated_title(&native_session_id),
        },
    );
}

fn finish_prompt(
    result: agent_client_protocol::Result<PromptResponse>,
    native_failure: Option<String>,
    events: &impl DriverEventSink,
) -> bool {
    let response = match result {
        Ok(response) => response,
        Err(error) => {
            let _ = events.send(DriverEvent::Error(error.to_string()));
            let _ = events.send(DriverEvent::TurnFinished {
                success: false,
                summary: None,
            });
            return false;
        }
    };
    // An agent can end a turn cleanly and still have failed upstream. Where
    // that failure is recoverable from the provider's own records, it outranks
    // the protocol's verdict: reporting success here would show the user an
    // empty answer and no reason for it.
    if let Some(failure) = native_failure {
        let _ = events.send(DriverEvent::Error(failure));
        let _ = events.send(DriverEvent::TurnFinished {
            success: false,
            summary: None,
        });
        return false;
    }
    let (success, summary) = match response.stop_reason {
        StopReason::EndTurn | StopReason::Cancelled => (true, None),
        StopReason::MaxTokens => (false, Some(tr!("session.agent_ran_out_of_context"))),
        StopReason::Refusal => (false, Some(tr!("session.agent_declined_turn"))),
        StopReason::MaxTurnRequests => (
            false,
            Some(tr!(
                "session.agent_stopped_reason",
                reason = "max_turn_requests"
            )),
        ),
        _ => (
            false,
            Some(tr!("session.agent_stopped_reason", reason = "unknown")),
        ),
    };
    let _ = events.send(DriverEvent::TurnFinished { success, summary });
    success
}

fn cancel_pending_permissions(pending: &PendingPermissions) {
    for (_, responder) in pending.lock().drain() {
        let _ = responder.respond(RequestPermissionResponse::new(
            RequestPermissionOutcome::Cancelled,
        ));
    }
}

fn cancel_pending_user_inputs(pending: &PendingAcpUserInputs) {
    for (_, pending) in pending.lock().drain() {
        let _ = pending
            .responder
            .respond(cancelled_user_input_response(pending.kind));
    }
}

fn cancelled_user_input_response(kind: AcpUserInputKind) -> Value {
    match kind {
        AcpUserInputKind::Cursor => json!({"answers": {}}),
        AcpUserInputKind::Xai => json!({"outcome": "cancelled"}),
    }
}

fn unwrap_xai_question_params(params: &Value) -> &Value {
    if matches!(
        params.get("method").and_then(Value::as_str),
        Some("x.ai/ask_user_question" | "_x.ai/ask_user_question")
    ) {
        params.get("params").unwrap_or(params)
    } else {
        params
    }
}

fn cursor_user_input_questions(params: &Value) -> Vec<UserInputQuestion> {
    params
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|question| {
            let text = question.get("prompt").and_then(Value::as_str)?.trim();
            if text.is_empty() {
                return None;
            }
            let mut options = question
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|option| {
                    let label = option.get("label").and_then(Value::as_str)?.trim();
                    (!label.is_empty()).then(|| UserInputOption {
                        label: label.to_owned(),
                        description: Some(label.to_owned()),
                    })
                })
                .collect::<Vec<_>>();
            if options.is_empty() {
                options.push(UserInputOption {
                    label: "OK".into(),
                    description: Some("Continue".into()),
                });
            }
            Some(UserInputQuestion {
                id: question
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .unwrap_or(text)
                    .to_owned(),
                header: "Question".into(),
                question: text.to_owned(),
                options,
                multi_select: question
                    .get("allowMultiple")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect()
}

fn cursor_user_input_response(params: &Value, submitted: &[UserInputAnswer]) -> Value {
    let mut answers = serde_json::Map::new();
    for question in params
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(id) = question.get("id").and_then(Value::as_str) else {
            continue;
        };
        let values = submitted
            .iter()
            .find(|answer| answer.question_id == id)
            .map(|answer| answer.answers.as_slice())
            .unwrap_or_default();
        let value = if question
            .get("allowMultiple")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            json!(values)
        } else {
            values
                .first()
                .map_or(Value::String(String::new()), |value| json!(value))
        };
        answers.insert(id.to_owned(), value);
    }
    json!({"answers": answers})
}

fn xai_user_input_questions(params: &Value) -> Vec<UserInputQuestion> {
    params
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, question)| {
            let text = question.get("question").and_then(Value::as_str)?.trim();
            if text.is_empty() {
                return None;
            }
            let mut options = question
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
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|description| !description.is_empty())
                            .map(str::to_owned),
                    })
                })
                .collect::<Vec<_>>();
            if options.is_empty() {
                options.push(UserInputOption {
                    label: "OK".into(),
                    description: Some("Continue".into()),
                });
            }
            Some(UserInputQuestion {
                id: question
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .unwrap_or(text)
                    .to_owned(),
                header: format!("Question {}", index + 1),
                question: text.to_owned(),
                options,
                multi_select: question
                    .get("multiSelect")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect()
}

fn xai_user_input_response(params: &Value, submitted: &[UserInputAnswer]) -> Value {
    let mut answers = serde_json::Map::new();
    let mut annotations = serde_json::Map::new();
    for question in params
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(question_text) = question.get("question").and_then(Value::as_str) else {
            continue;
        };
        let id = question
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(question_text);
        let values = submitted
            .iter()
            .find(|answer| answer.question_id == id || answer.question_id == question_text)
            .map(|answer| answer.answers.as_slice())
            .unwrap_or_default();
        let options = question
            .get("options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        let option_labels = options
            .iter()
            .filter_map(|option| option.get("label").and_then(Value::as_str))
            .collect::<Vec<_>>();
        let selected = values
            .iter()
            .filter(|value| option_labels.contains(&value.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        let notes = values
            .iter()
            .filter(|value| !option_labels.contains(&value.as_str()))
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        let preview = if question
            .get("multiSelect")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            None
        } else {
            selected.iter().find_map(|selected| {
                options.iter().find_map(|option| {
                    (option.get("label").and_then(Value::as_str) == Some(selected.as_str()))
                        .then(|| {
                            option
                                .get("preview")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|preview| !preview.is_empty())
                                .map(str::to_owned)
                        })
                        .flatten()
                })
            })
        };
        answers.insert(
            question_text.to_owned(),
            json!(if selected.is_empty() && !notes.is_empty() {
                vec!["Other".to_owned()]
            } else {
                selected
            }),
        );
        let mut annotation = serde_json::Map::new();
        if let Some(preview) = preview {
            annotation.insert("preview".into(), Value::String(preview));
        }
        if !notes.is_empty() {
            annotation.insert("notes".into(), Value::String(notes));
        }
        if !annotation.is_empty() {
            annotations.insert(question_text.to_owned(), Value::Object(annotation));
        }
    }
    let mut response = json!({"outcome": "accepted", "answers": answers});
    if !annotations.is_empty() {
        response["annotations"] = Value::Object(annotations);
    }
    response
}

// Antigravity already reviews edit and auto modes. A request that still
// reaches us needs the user. A local decision must never persist a grant.
fn automatic_permission(
    request: &RequestPermissionRequest,
    provider: ProviderKind,
    mode: RuntimeMode,
) -> Option<RequestPermissionOutcome> {
    let allow = mode == RuntimeMode::FullAccess
        || (mode == RuntimeMode::AutoAcceptEdits
            && provider != ProviderKind::Antigravity
            && request.tool_call.fields.kind == Some(ToolKind::Edit));
    if !allow {
        return None;
    }
    request
        .options
        .iter()
        .find(|option| option.kind == PermissionOptionKind::AllowOnce)
        .map(|option| {
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                option.option_id.clone(),
            ))
        })
}

fn handle_permission_request(
    request: RequestPermissionRequest,
    responder: PermissionResponder,
    provider: ProviderKind,
    mode: RuntimeMode,
    pending: &PendingPermissions,
    events: &impl DriverEventSink,
) -> agent_client_protocol::Result<()> {
    if let Some(outcome) = automatic_permission(&request, provider, mode) {
        return responder.respond(RequestPermissionResponse::new(outcome));
    }
    if request.options.is_empty() {
        return responder.respond(RequestPermissionResponse::new(
            RequestPermissionOutcome::Cancelled,
        ));
    }
    let request_id = responder.id().to_string();
    let params = serde_json::to_value(&request)?;
    let options = request
        .options
        .iter()
        .map(|option| PermissionOption {
            id: option.option_id.to_string(),
            label: option.name.clone(),
            allow: matches!(
                option.kind,
                PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways
            ),
        })
        .collect::<Vec<_>>();

    let title = params
        .pointer("/toolCall/title")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| tr!("permission.run_a_tool"));
    let detail = permission_reason(&params).unwrap_or_else(|| {
        params
            .pointer("/toolCall/kind")
            .and_then(Value::as_str)
            .map(|kind| tr!("permission.agent_wants_to", action = kind))
            .unwrap_or_else(|| tr!("permission.agent_asks_for_permission"))
    });
    pending.lock().insert(request_id.clone(), responder);
    if events
        .send(DriverEvent::Permission {
            request_id: request_id.clone(),
            title,
            detail,
            options,
        })
        .is_err()
        && let Some(responder) = pending.lock().remove(&request_id)
    {
        let _ = responder.respond(RequestPermissionResponse::new(
            RequestPermissionOutcome::Cancelled,
        ));
    }
    Ok(())
}

// Cursor and Grok shipped lifecycle names before ACP v1 standardized
// subagent_update. Decode just those variants before the closed SDK enum.
fn handle_acp_notification(
    provider: ProviderKind,
    params: Value,
    events: &impl DriverEventSink,
    state: &mut AcpStreamState,
) -> agent_client_protocol::Result<()> {
    let Some(session) = field(&params, "sessionId") else {
        return Ok(());
    };
    let update = &params["update"];
    if matches!(
        (provider, field(update, "sessionUpdate")),
        (
            ProviderKind::Cursor,
            Some("subagent_spawned" | "subagent_state_update")
        ) | (
            ProviderKind::Grok,
            Some("subagent_spawned" | "subagent_progress" | "subagent_finished")
        )
    ) {
        state.route_child(provider, session, update, events);
    } else if let Ok(notification) = serde_json::from_value::<SessionNotification>(params) {
        handle_session_update(provider, notification, events, state)?;
    }
    Ok(())
}

struct AcpChild {
    item: BackgroundWorkItem,
    cancel: bool,
    grok: bool,
}

fn child_status(status: &str) -> Option<BackgroundWorkStatus> {
    use BackgroundWorkStatus::*;
    match status {
        "pending" => Some(Starting),
        "running" | "requires_action" => Some(Running),
        "completed" | "success" => Some(Completed),
        "failed" | "error" => Some(Failed),
        "cancelled" | "killed" | "stopped" => Some(Stopped),
        "disconnected" | "unknown" => Some(Lost),
        _ => None,
    }
}

impl AcpStreamState {
    fn accepts_question(&self, outer: &Value, inner: &Value) -> bool {
        let Some(root) = self.root_id.as_deref() else {
            return false;
        };
        [outer, inner]
            .iter()
            .all(|params| match params.get("sessionId") {
                None => self.accepts_interaction(root),
                Some(id) => id.as_str().is_some_and(|id| self.accepts_interaction(id)),
            })
    }

    fn accepts_interaction(&self, session: &str) -> bool {
        self.resume_updates.is_none()
            && self.root_id.as_deref().is_some_and(|root| {
                root == session
                    || self.children.get(session).is_some_and(|child| {
                        // Grok IDs are run handles, not ACP session IDs.
                        !child.grok && child.item.status.is_live()
                    })
            })
    }

    fn receive(
        &mut self,
        provider: ProviderKind,
        mut params: Value,
        loading_history: bool,
        events: &impl DriverEventSink,
    ) -> agent_client_protocol::Result<()> {
        let kind = field(&params["update"], "sessionUpdate");
        if loading_history {
            // A replayed association can be the only announcement of a
            // parent. Neither historical activity nor grants are current.
            if kind == Some("subagent_update")
                && let Some(update) = params.get_mut("update").and_then(Value::as_object_mut)
            {
                update.remove("state");
                update.remove("capabilities");
                let child_id = update
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                handle_acp_notification(provider, params, &super::detached_events(), self)?;
                if let Some(child) = child_id.and_then(|id| self.children.get_mut(&id)) {
                    child.item.status = BackgroundWorkStatus::Lost;
                }
            }
            return Ok(());
        }
        if let Some(early) = &mut self.resume_updates {
            // A failed resume can emit root text as well as child traffic.
            // Publish neither until the session has been confirmed.
            early.push(params);
            return Ok(());
        }
        handle_acp_notification(provider, params, events, self)
    }

    fn attach(
        &mut self,
        provider: ProviderKind,
        root: String,
        events: &impl DriverEventSink,
    ) -> agent_client_protocol::Result<()> {
        let pending = self.resume_updates.take();
        if self.root_id.as_ref() != Some(&root) {
            self.children.clear();
            self.root_id = Some(root);
        } else {
            for update in pending.into_iter().flatten() {
                handle_acp_notification(provider, update, events, self)?;
            }
        }
        Ok(())
    }

    /// Only a parent can register a child. Updates carrying a different
    /// session ID must never turn into text, tools or metadata of the root.
    fn route_child(
        &mut self,
        provider: ProviderKind,
        session: &str,
        update: &Value,
        events: &impl DriverEventSink,
    ) -> bool {
        let Some(root) = self.root_id.as_deref() else {
            return false;
        };
        let is_root = session == root;
        if !is_root && !self.children.contains_key(session) {
            return true;
        }
        let kind = field(update, "sessionUpdate").unwrap_or_default();
        // Fx sends approval check cards on the parent session and encodes
        // their owner in the call ID. Permission RPCs remain untouched.
        if is_root
            && provider == ProviderKind::Fx
            && matches!(kind, "tool_call" | "tool_call_update")
            && let Some((name, _)) = field(update, "toolCallId")
                .and_then(|id| id.strip_prefix("subagent:"))
                .and_then(|id| id.split_once(':'))
            && let Some(id) = self.fx_calls.get(name)
        {
            if let Some(title) = field(update, "title") {
                subagent::append(events, id, &format!("\n{title}\n"));
            }
            return true;
        }
        let (id, grok) = match (provider, kind) {
            (_, "subagent_update") => (field(update, "sessionId"), false),
            (ProviderKind::Cursor, "subagent_spawned" | "subagent_state_update") => {
                (field(update, "subagentSessionId"), false)
            }
            (
                ProviderKind::Grok,
                "subagent_spawned" | "subagent_progress" | "subagent_finished",
            ) => (field(update, "subagent_id"), true),
            _ if is_root => return false,
            _ => {
                match kind {
                    // A session_message is a replaceable snapshot in the
                    // enclosing transcript. Keep it as the latest update;
                    // never synthesize a second entry on the other side.
                    "session_message" if update.get("content").is_some() => {
                        let text = update["content"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|b| b.get("text")?.as_str())
                            .collect::<Vec<_>>()
                            .join("\n");
                        if let Some(child) = self.children.get(session) {
                            let mut item = child.item.clone();
                            item.detail = Some(text);
                            subagent::publish(events, item);
                        }
                    }
                    "agent_message_chunk" | "session_message_chunk" => {
                        if let Some(text) = update.pointer("/content/text").and_then(Value::as_str)
                        {
                            subagent::append(events, session, text);
                        }
                    }
                    "tool_call" | "tool_call_update" => {
                        if kind == "tool_call"
                            && let Some(title) = field(update, "title")
                        {
                            subagent::append(events, session, &format!("\n{title}\n"));
                        }
                        if matches!(field(update, "status"), Some("completed" | "failed")) {
                            for block in update["content"].as_array().into_iter().flatten() {
                                if let Some(text) =
                                    block.pointer("/content/text").and_then(Value::as_str)
                                {
                                    subagent::append(events, session, text);
                                }
                            }
                        }
                    }
                    _ => {}
                }
                return true;
            }
        };
        let Some(id) = id.filter(|id| *id != session && *id != root) else {
            return true;
        };
        let child = self.children.entry(id.to_owned()).or_insert_with(|| {
            let mut item = subagent::new(id, None, None, BackgroundWorkStatus::Starting);
            item.parent_id = Some(session.to_owned());
            item.background = true;
            AcpChild {
                item,
                cancel: false,
                grok,
            }
        });
        let item = &mut child.item;
        if item.parent_id.as_deref() != Some(session) || child.grok != grok {
            return true;
        }
        if update.get("capabilities").is_some() {
            child.cancel = update["capabilities"]["cancel"].is_object();
        }
        let mut output = None;
        match kind {
            "subagent_update" => {
                if update.get("title").is_some() {
                    item.title = field(update, "title")
                        .map(str::to_owned)
                        .unwrap_or_else(|| tr!("background.subagent"));
                }
                if update.get("description").is_some() {
                    item.command = field(update, "description").map(str::to_owned);
                }
                if update.get("cwd").is_some() {
                    item.cwd = field(update, "cwd").map(str::to_owned);
                }
                if let Some(state) = update.get("state") {
                    item.detail = state
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    item.status = match field(state, "state") {
                        Some("idle") => match field(state, "stopReason") {
                            Some("error" | "refusal" | "max_tokens" | "max_turn_requests") => {
                                BackgroundWorkStatus::Failed
                            }
                            Some("cancelled") => BackgroundWorkStatus::Stopped,
                            _ => BackgroundWorkStatus::Completed,
                        },
                        Some(other) => child_status(other).unwrap_or(BackgroundWorkStatus::Lost),
                        None => BackgroundWorkStatus::Lost,
                    };
                }
            }
            "subagent_spawned" => {
                let role = field(update, if grok { "subagent_type" } else { "name" });
                item.role = role.map(str::to_owned);
                item.command =
                    field(update, if grok { "description" } else { "task" }).map(str::to_owned);
                if let Some(label) = role.or(item.command.as_deref()) {
                    item.title = label.chars().take(120).collect();
                }
                if !grok {
                    let cursor = &update["_meta"]["cursor"];
                    item.origin_activity_id = field(cursor, "toolCallId").map(str::to_owned);
                    item.model = field(cursor, "model").map(str::to_owned);
                }
                item.status = BackgroundWorkStatus::Running;
            }
            "subagent_progress" if item.status.is_live() => {
                if item.status == BackgroundWorkStatus::Running {
                    return true;
                }
                item.status = BackgroundWorkStatus::Running;
            }
            "subagent_state_update" | "subagent_finished" => {
                if let Some(status) =
                    field(update, if grok { "status" } else { "state" }).and_then(child_status)
                {
                    item.status = status;
                }
                if grok {
                    output = field(update, "output").and_then(grok_child_output);
                }
            }
            _ => return true,
        }
        item.can_stop =
            item.status.is_stoppable() && if grok { self.grok_cancel } else { child.cancel };
        item.control_id = item.can_stop.then(|| id.to_owned());
        let mut published = item.clone();
        published.output = output;
        subagent::publish(events, published);
        true
    }

    // Grok can also identify the task in a spawn tool reply. Correlate
    // only a native spawn, never an arbitrary tool printing a child ID.
    fn observe_grok_spawn(&mut self, update: &mut Value, events: &impl DriverEventSink) {
        let Some(call) = field(update, "toolCallId") else {
            return;
        };
        if field(update, "name") == Some("spawn_subagent") {
            let args = &update["rawInput"];
            self.grok_spawns.entry(call.to_owned()).or_insert_with(|| {
                (
                    field(args, "description").map(str::to_owned),
                    field(args, "prompt").map(str::to_owned),
                )
            });
        }
        if !matches!(field(update, "status"), Some("completed" | "failed")) {
            return;
        }
        let Some((description, prompt)) = self.grok_spawns.remove(call) else {
            return;
        };
        let raw = &update["rawOutput"];
        let completed = field(raw, "type") == Some("SubagentCompleted");
        let id = if completed {
            field(raw, "subagent_id")
        } else if field(raw, "type") == Some("Text") {
            field(raw, "text").and_then(|text| {
                text.lines().find_map(|line| {
                    let id = line.strip_prefix("subagent_id:")?.trim();
                    (!id.is_empty() && !id.contains(char::is_whitespace)).then_some(id)
                })
            })
        } else {
            None
        };
        let (Some(id), Some(root)) = (id, self.root_id.as_deref()) else {
            return;
        };
        if id == root || update["status"] != "completed" {
            return;
        }
        let child = self.children.entry(id.to_owned()).or_insert_with(|| {
            let mut item = subagent::new(
                id,
                description.as_deref().or(prompt.as_deref()),
                Some(call),
                BackgroundWorkStatus::Running,
            );
            item.background = true;
            item.parent_id = Some(root.to_owned());
            AcpChild {
                item,
                cancel: false,
                grok: true,
            }
        });
        if !child.grok || child.item.parent_id.as_deref() != Some(root) {
            return;
        }
        let item = &mut child.item;
        item.origin_activity_id = Some(call.to_owned());
        if prompt.is_some() {
            item.command = prompt;
        }
        if completed && item.status.is_live() {
            item.status = BackgroundWorkStatus::Completed;
        }
        item.can_stop = self.grok_cancel && item.status.is_stoppable();
        item.control_id = item.can_stop.then(|| id.to_owned());
        let mut published = item.clone();
        if completed {
            published.output = field(raw, "output").and_then(grok_child_output);
            // The same machine-readable blocks can appear on the parent
            // activity, either in content or in the raw output fallback.
            if let Some(blocks) = update.get_mut("content").and_then(Value::as_array_mut) {
                for block in blocks {
                    if let Some(text) = block.pointer_mut("/content/text")
                        && let Some(value) = text.as_str()
                    {
                        *text = Value::String(grok_child_output(value).unwrap_or_default());
                    }
                }
            }
            update["rawOutput"] = json!(published.output);
        }
        subagent::publish(events, published);
    }

    // Older agents expose the delegation only as an ordinary parent tool.
    // Keep the tool in the transcript and project exactly its reported scope.
    fn observe_delegation(
        &mut self,
        provider: ProviderKind,
        update: &Value,
        events: &impl DriverEventSink,
    ) {
        let Some(id) = field(update, "toolCallId") else {
            return;
        };
        let input = &update["rawInput"];
        let name = field(update, "name");
        let running = BackgroundWorkStatus::Running;
        let mut new = Vec::new();
        if !self.delegations.contains_key(id) {
            match provider {
                ProviderKind::Kimi => {
                    // Kimi emits an initial Agent header followed by an upgrade
                    // whose human title includes the resolved profile.
                    let title = field(update, "title").unwrap_or_default();
                    let announced =
                        name == Some("Agent") || title == "Agent" || self.kimi_headers.contains(id);
                    let launch = title.starts_with("Launching ") && title.contains(" agent: ");
                    if (announced || launch)
                        && let (Some(description), Some(prompt)) =
                            (field(input, "description"), field(input, "prompt"))
                    {
                        let mut item = subagent::new(id, Some(description), Some(id), running);
                        item.command = Some(prompt.to_owned());
                        item.role = field(input, "subagent_type").map(str::to_owned);
                        new.push(item);
                    } else if announced {
                        self.kimi_headers.insert(id.to_owned());
                    }
                }
                ProviderKind::Antigravity if name == Some("invoke_subagent") => {
                    for (index, spec) in input["Subagents"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .enumerate()
                    {
                        let Some(prompt) = field(spec, "Prompt") else {
                            continue;
                        };
                        let role = field(spec, "Role").or_else(|| field(spec, "TypeName"));
                        let mut item =
                            subagent::new(&format!("{id}:{index}"), role, Some(id), running);
                        item.command = Some(prompt.to_owned());
                        item.role = role.map(str::to_owned);
                        item.cwd = field(spec, "Workspace").map(str::to_owned);
                        new.push(item);
                    }
                }
                ProviderKind::Fx
                    if name == Some("subagent")
                        && update.pointer("/_meta/fx/toolCall/mcp").is_none() =>
                {
                    let args = input.get("request").unwrap_or(input);
                    if field(args, "action") == Some("message")
                        && let (Some(agent), Some(message)) =
                            (field(args, "agent"), field(args, "message"))
                    {
                        let mut item = subagent::new(id, Some(agent), Some(id), running);
                        item.command = Some(message.to_owned());
                        item.role = Some(agent.to_owned());
                        self.fx_calls.insert(agent.to_owned(), id.to_owned());
                        new.push(item);
                    }
                }
                _ => {}
            }
        }
        if !new.is_empty() {
            for item in &new {
                subagent::publish(events, item.clone())
            }
            self.delegations.insert(id.to_owned(), new);
        }
        if let Some(status @ ("completed" | "failed")) = field(update, "status") {
            self.kimi_headers.remove(id);
            let Some(mut items) = self.delegations.remove(id) else {
                return;
            };
            // Fx's first completion acknowledges dispatch. A later completion
            // on that same call carries the report.
            if provider == ProviderKind::Fx
                && status == "completed"
                && field(update, "title").is_some_and(|s| s.starts_with("sent to "))
            {
                self.delegations.insert(id.to_owned(), items);
                return;
            }
            let single = items.len() == 1;
            for mut item in items.drain(..) {
                item.status = if status == "completed" {
                    BackgroundWorkStatus::Completed
                } else {
                    BackgroundWorkStatus::Failed
                };
                if single {
                    item.output = update["content"].as_array().and_then(|blocks| {
                        let text = blocks
                            .iter()
                            .filter_map(|b| b.pointer("/content/text")?.as_str())
                            .collect::<Vec<_>>()
                            .join("\n");
                        (!text.is_empty()).then_some(text)
                    });
                    // Fx already forwarded the delegated tools under this
                    // call id. The final report extends that same log.
                    if provider == ProviderKind::Fx
                        && let Some(report) = item.output.take()
                    {
                        subagent::append(events, &item.key.provider_id, &report);
                    }
                }
                subagent::publish(events, item);
            }
        }
    }
}

// Grok may wrap private metadata or a duplicate machine-readable result
// around the display text. An unterminated control block stays hidden.
fn grok_child_output(output: &str) -> Option<String> {
    let mut clean = String::new();
    let mut rest = output;
    while let Some(index) = rest.find("<subagent_") {
        clean.push_str(&rest[..index]);
        rest = &rest[index..];
        let end = if rest.starts_with("<subagent_meta>") {
            "</subagent_meta>"
        } else if rest.starts_with("<subagent_result>") {
            "</subagent_result>"
        } else {
            clean.push('<');
            rest = &rest[1..];
            continue;
        };
        rest = rest.split_once(end).map_or("", |(_, tail)| tail);
    }
    clean.push_str(rest);
    (!clean.trim().is_empty()).then(|| clean.trim().to_owned())
}

const GROK_CANCEL: &str = "_x.ai/subagent/cancel";

// No server capability describes this extension. A missing-argument error
// identifies servers that accept it without targeting an actual session.
fn probe_grok_child_cancel(connection: &ConnectionTo<Agent>, state: Arc<Mutex<AcpStreamState>>) {
    if let Ok(probe) = UntypedMessage::new(GROK_CANCEL, json!({})) {
        let _ = connection
            .send_request(probe)
            .on_receiving_result(async move |reply| {
                if let Err(error) = reply {
                    state.lock().grok_cancel = error.code
                        == agent_client_protocol::ErrorCode::INVALID_PARAMS
                        && error
                            .data
                            .as_ref()
                            .and_then(Value::as_str)
                            .is_some_and(|s| s.contains("missing field `subagentId`"));
                }
                Ok(())
            });
    }
}

fn stop_acp_child(
    connection: &ConnectionTo<Agent>,
    state: &Arc<Mutex<AcpStreamState>>,
    events: &DriverEventSender,
    key: &BackgroundWorkKey,
    id: &str,
) -> Result<(), String> {
    let root = {
        let guard = state.lock();
        let Some(child) = guard.children.get(id).filter(|c| {
            key.kind == BackgroundWorkKind::Subagent
                && c.item.key == *key
                && c.item.can_stop
                && c.item.status.is_stoppable()
                && c.item.control_id.as_deref() == Some(id)
                && guard.root_id.as_deref() != Some(id)
        }) else {
            return Err(tr!("background.stop_not_running"));
        };
        if !child.grok {
            return connection
                .send_notification(CancelNotification::new(SessionId::new(id.to_owned())))
                .map_err(|error| error.to_string());
        }
        guard
            .root_id
            .clone()
            .ok_or_else(|| tr!("background.stop_not_running"))?
    };
    let request = UntypedMessage::new(GROK_CANCEL, json!({"sessionId":root,"subagentId":id}))
        .map_err(|error| error.to_string())?;
    let state = state.clone();
    let events = events.clone();
    let key = key.clone();
    let control_id = id.to_owned();
    connection
        .send_request(request)
        .on_receiving_result(async move |reply| {
            let mut state = state.lock();
            let Some(child) = state
                .children
                .get_mut(&key.provider_id)
                .filter(|child| child.item.status.is_live())
            else {
                return Ok(());
            };
            match reply {
                Ok(response)
                    if field(&response, "subagentId") == Some(key.provider_id.as_str()) =>
                {
                    let outcome = &response["outcome"];
                    let status = match field(outcome, "kind") {
                        Some("already_finished") => field(outcome, "status").and_then(child_status),
                        Some("not_found") => Some(BackgroundWorkStatus::Lost),
                        Some("cancelled") => Some(BackgroundWorkStatus::Stopped),
                        _ if response["cancelled"] == true => Some(BackgroundWorkStatus::Stopped),
                        _ => None,
                    };
                    if let Some(status) = status {
                        child.item.status = status;
                        subagent::publish(&events, child.item.clone());
                    } else {
                        subagent::stop_failed(
                            &events,
                            key,
                            control_id,
                            tr!("background.stop_not_running"),
                        );
                    }
                }
                Err(error) => subagent::stop_failed(&events, key, control_id, error.to_string()),
                _ => subagent::stop_failed(
                    &events,
                    key,
                    control_id,
                    tr!("background.stop_not_running"),
                ),
            }
            Ok(())
        })
        .map_err(|error| error.to_string())
}

fn handle_session_update(
    provider: ProviderKind,
    notification: SessionNotification,
    events: &impl DriverEventSink,
    state: &mut AcpStreamState,
) -> agent_client_protocol::Result<()> {
    let mut update = serde_json::to_value(notification.update)?;
    let session_id = notification.session_id.to_string();
    if state.route_child(provider, &session_id, &update, events) {
        return Ok(());
    }
    let kind = update.get("sessionUpdate").and_then(Value::as_str);
    if provider == ProviderKind::Fx
        && !state.produced_content
        && kind == Some("agent_message_chunk")
        && update
            .pointer("/content/text")
            .and_then(Value::as_str)
            .is_some_and(fx_context_notice)
    {
        return Ok(());
    }
    if matches!(
        kind,
        Some(
            "agent_message_chunk"
                | "agent_thought_chunk"
                | "tool_call"
                | "tool_call_update"
                | "plan"
        )
    ) {
        state.produced_content = true;
    }
    match kind {
        Some("agent_message_chunk") => {
            if let Some(text) = update
                .pointer("/content/text")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                let _ = events.send(DriverEvent::TextDelta(text.to_owned()));
            }
        }
        Some("agent_thought_chunk") => {
            if let Some(text) = update
                .pointer("/content/text")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                let _ = events.send(DriverEvent::ReasoningDelta(text.to_owned()));
            }
        }
        Some("tool_call" | "tool_call_update") => {
            if provider == ProviderKind::Grok {
                state.observe_grok_spawn(&mut update, events);
            }
            state.observe_delegation(provider, &update, events);
            tool_activity(&update, events, state);
        }
        Some("plan") => {
            let _ = events.send(DriverEvent::Activity {
                id: Some("acp-plan".into()),
                kind: ActivityKind::Plan,
                title: tr!("activity.plan_updated"),
                detail: None,
                complete: false,
            });
        }
        Some("available_commands_update") => {
            let commands = update
                .get("availableCommands")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|command| {
                            let name = command.get("name").and_then(Value::as_str)?;
                            Some(crate::model::ReportedCommand {
                                name: name.to_owned(),
                                description: command
                                    .get("description")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if !commands.is_empty() {
                let _ = events.send(DriverEvent::AvailableCommands(commands));
            }
        }
        Some("session_info_update") => {
            if update.get("title").is_some() {
                let title = update
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let _ = events.send(DriverEvent::AutoTitleUpdated(title));
            }
        }
        Some("usage_update") => {
            let used = update
                .get("used")
                .and_then(Value::as_u64)
                .filter(|used| *used > 0);
            let window = ["max", "limit", "size", "contextWindow", "context_window"]
                .into_iter()
                .find_map(|key| update.get(key).and_then(Value::as_u64))
                .filter(|window| *window > 0);
            if used.is_some() || window.is_some() {
                let _ = events.send(DriverEvent::UsageUpdated {
                    context_tokens: used,
                    context_window: window,
                });
            }
        }
        // `user_message_chunk` is Launcher's own prompt echoed back. Other typed
        // updates currently have no transcript representation.
        _ => {}
    }
    Ok(())
}

fn fx_context_notice(text: &str) -> bool {
    text.starts_with("[context] ") || text.starts_with("skill discovery warning: ")
}

#[derive(Default)]
struct AcpStreamState {
    root_id: Option<String>,
    resume_updates: Option<Vec<Value>>,
    children: HashMap<String, AcpChild>,
    grok_cancel: bool,
    grok_spawns: HashMap<String, (Option<String>, Option<String>)>,
    delegations: HashMap<String, Vec<BackgroundWorkItem>>,
    kimi_headers: std::collections::HashSet<String>,
    fx_calls: HashMap<String, String>,
    tools: HashMap<String, (ActivityKind, String)>,
    /// Whether the running turn has produced anything visible. A turn that
    /// ends having produced nothing is the shape a swallowed provider error
    /// takes, which is what makes a native failure worth looking up.
    produced_content: bool,
}

/// Pull the agent's explanation out of a permission request's tool call.
fn permission_reason(params: &Value) -> Option<String> {
    let content = params
        .pointer("/toolCall/content")
        .and_then(Value::as_array)?;
    let reason = content
        .iter()
        .filter_map(|entry| {
            entry
                .pointer("/content/text")
                .or_else(|| entry.get("text"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        })
        .collect::<Vec<_>>()
        .join("\n");
    (!reason.is_empty()).then(|| truncate(&reason, 400))
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    text.chars()
        .take(max_chars)
        .chain(std::iter::once('…'))
        .collect()
}

fn tool_activity(update: &Value, events: &impl DriverEventSink, state: &mut AcpStreamState) {
    let id = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let status = update
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("pending");
    let complete = matches!(status, "completed" | "failed");
    let failed = status == "failed";

    let wire_kind = update.get("kind").and_then(Value::as_str);
    let raw_wire_title = update.get("title").and_then(Value::as_str);
    let wire_title = match raw_wire_title {
        Some(title) if title.contains("../../") => update
            .pointer("/locations/0/path")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .or(raw_wire_title),
        other => other,
    };
    let stored = id.as_ref().and_then(|id| {
        if complete {
            state.tools.remove(id)
        } else {
            state.tools.get(id).cloned()
        }
    });
    let mut kind = wire_kind
        .map(classify)
        .or_else(|| stored.as_ref().map(|(kind, _)| *kind))
        .unwrap_or(ActivityKind::Tool);
    if matches!(kind, ActivityKind::Search | ActivityKind::Tool)
        && let Some(wire_title) = wire_title
    {
        let named_kind = ActivityKind::from_tool_name(wire_title);
        if named_kind != ActivityKind::Tool {
            kind = named_kind;
        }
    }
    let arguments = update.get("rawInput").filter(|value| !value.is_null());
    let title = activity::input_title(arguments)
        .or_else(|| {
            wire_title
                .filter(|title| !title.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| stored.map(|(_, title)| title))
        .unwrap_or_else(|| "Tool".to_owned());
    if !complete && let Some(id) = id.as_ref() {
        state.tools.insert(id.clone(), (kind, title.clone()));
    }

    let output = update
        .get("content")
        .filter(|value| !value.is_null())
        .or_else(|| update.get("rawOutput").filter(|value| !value.is_null()));
    let item =
        activity::tool_activity(id, kind, title, arguments, output, output, failed, complete)
            .with_activity_source(Some(update))
            .with_tool_name(
                arguments
                    .and_then(|input| input.get("tool_name"))
                    .and_then(Value::as_str)
                    .or_else(|| update.get("name").and_then(Value::as_str))
                    .or_else(|| wire_title.filter(|title| title.starts_with("mcp__"))),
            );
    let _ = events.send(DriverEvent::RichActivity(item));
}

fn classify(kind: &str) -> ActivityKind {
    match kind {
        "execute" => ActivityKind::Command,
        "edit" | "delete" | "move" => ActivityKind::FileChange,
        "read" => ActivityKind::FileRead,
        "search" | "fetch" => ActivityKind::Search,
        "think" => ActivityKind::Reasoning,
        _ => ActivityKind::Tool,
    }
}

impl DriverControl for AcpDriver {
    fn prompt(&self, prompt: String) {
        let _ = self.commands.try_send(CommandMessage::Prompt(prompt));
    }

    fn supports_steer(&self) -> bool {
        self.supports_steer
    }

    fn steer(&self, prompt: String) {
        let _ = self.commands.try_send(CommandMessage::Steer(prompt));
    }

    fn cancel(&self) {
        let _ = self.commands.try_send(CommandMessage::Cancel);
    }

    fn stop_background_work(&self, key: BackgroundWorkKey, control_id: String) {
        let _ = self
            .commands
            .try_send(CommandMessage::StopChild { key, control_id });
    }

    fn cancel_computer_use(&self) {
        if let Some(computer_use) = self.computer_use.as_ref() {
            computer_use.stop();
        }
    }

    fn respond(&self, request_id: String, option_id: String) {
        let _ = self.commands.try_send(CommandMessage::Respond {
            request_id,
            option_id,
        });
    }

    fn respond_user_input(&self, request_id: String, answers: Vec<UserInputAnswer>) {
        let _ = self.commands.try_send(CommandMessage::RespondUserInput {
            request_id,
            answers,
        });
    }

    fn apply_options(&self, options: SessionOptions) -> bool {
        if options.mode != self.mode {
            return false;
        }
        let (ack, result) = crossbeam_channel::bounded(1);
        self.commands
            .try_send(CommandMessage::Options(options, ack))
            .is_ok()
            && result
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or(false)
    }
}

impl Drop for AcpDriver {
    fn drop(&mut self) {
        self.cancel_computer_use();
        let _ = self.commands.try_send(CommandMessage::Shutdown);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_time_edit_grants_are_automatic_outside_full_access() {
        for kind in ["edit", "execute", "fetch", "other", "delete", "move"] {
            let mut request: RequestPermissionRequest = serde_json::from_value(json!({
                "sessionId":"saved", "toolCall":{"toolCallId":"x","title":"edit","kind":kind},
                "options":[
                    {"optionId":"always","name":"Always","kind":"allow_always"},
                    {"optionId":"deny","name":"Deny","kind":"reject_once"},
                    {"optionId":"once","name":"Once","kind":"allow_once"},
                ],
            }))
            .unwrap();
            for provider in [
                ProviderKind::Fx,
                ProviderKind::Cursor,
                ProviderKind::Kimi,
                ProviderKind::Grok,
                ProviderKind::Antigravity,
            ] {
                for mode in [
                    RuntimeMode::Ask,
                    RuntimeMode::Auto,
                    RuntimeMode::AutoAcceptEdits,
                    RuntimeMode::FullAccess,
                ] {
                    let automatic = mode == RuntimeMode::FullAccess
                        || (mode == RuntimeMode::AutoAcceptEdits
                            && kind == "edit"
                            && provider != ProviderKind::Antigravity);
                    let outcome = automatic_permission(&request, provider, mode);
                    assert_eq!(outcome.is_some(), automatic);
                    if let Some(outcome) = outcome {
                        assert_eq!(serde_json::to_value(outcome).unwrap()["optionId"], "once");
                    }
                }
            }
            request.options.pop();
            // Persistent grant plus deny, then just deny, then no choices.
            for _ in 0..3 {
                assert!(
                    automatic_permission(&request, ProviderKind::Cursor, RuntimeMode::FullAccess)
                        .is_none()
                );
                if !request.options.is_empty() {
                    request.options.remove(0);
                }
            }
        }
    }

    #[cfg(unix)]
    fn control_peer(
        provider: ProviderKind,
        restore: bool,
    ) -> (AcpDriver, crossbeam_channel::Receiver<DriverEvent>) {
        let cursor = restore.then(|| {
            ProviderResumeCursor::from_session_id(
                provider,
                if provider == ProviderKind::Antigravity {
                    "no-sandbox".into()
                } else {
                    "existing".into()
                },
            )
        });
        control_peer_with_cursor(provider, cursor, None)
    }

    #[cfg(unix)]
    fn control_peer_with_cursor(
        provider: ProviderKind,
        provider_cursor: Option<ProviderResumeCursor>,
        model: Option<String>,
    ) -> (AcpDriver, crossbeam_channel::Receiver<DriverEvent>) {
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (events, rx) = crate::driver::test_event_channel();
        let driver = AcpDriver::start(
            provider,
            DriverStartOptions {
                binary: cwd.join("src/driver/fixtures/acp-controls.sh"),
                cwd: cwd.to_owned(),
                mode: if provider == ProviderKind::Antigravity {
                    RuntimeMode::Auto
                } else {
                    RuntimeMode::Ask
                },
                model,
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                computer_use_enabled: false,
                provider_cursor,
            },
            events,
        )
        .unwrap();
        (driver, rx)
    }

    #[cfg(unix)]
    #[test]
    fn initial_model_failure_preserves_the_unsent_branch_context() {
        let (driver, rx) = control_peer_with_cursor(
            ProviderKind::Cursor,
            Some(ProviderResumeCursor::Cursor {
                session_id: String::new(),
                fork_context: Some("[historical context]".into()),
            }),
            Some("invalid".into()),
        );
        driver.prompt("next".into());
        let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(next(), DriverEvent::Error(message) if message.contains("model denied")));
        assert!(matches!(next(), DriverEvent::ProcessExited));
    }

    #[cfg(unix)]
    #[test]
    fn hot_config_requires_the_requested_value_and_current_account() {
        let start = |provider, session: &str| {
            let (driver, rx) = control_peer_with_cursor(
                provider,
                Some(ProviderResumeCursor::from_session_id(
                    provider,
                    session.into(),
                )),
                None,
            );
            assert!(matches!(
                rx.recv_timeout(Duration::from_secs(5)),
                Ok(DriverEvent::Connected { .. })
            ));
            (driver, rx)
        };
        let options = |model: &str| SessionOptions {
            mode: RuntimeMode::Ask,
            model: Some(model.into()),
            reasoning_effort: None,
            service_tier: None,
            context_window: None,
        };
        let (cursor, _rx) = start(ProviderKind::Cursor, "picker");
        assert!(cursor.apply_options(options("base")));
        assert!(!cursor.apply_options(options("other")));
        for window in ["128k", "512k"] {
            assert!(!cursor.apply_options(SessionOptions {
                context_window: Some(window.into()),
                ..options("base")
            }));
        }
        assert!(!cursor.apply_options(SessionOptions {
            service_tier: Some("fast".into()),
            ..options("base")
        }));
        assert!(!cursor.apply_options(SessionOptions {
            reasoning_effort: Some("high".into()),
            ..options("base")
        }));
        let (fx, _rx) = start(ProviderKind::Fx, "route");
        assert!(fx.apply_options(options("vendor/base")));
        assert!(!fx.apply_options(options("base")));
    }

    #[cfg(unix)]
    #[test]
    fn native_sandbox_fallback_reports_effective_mode_on_attach_and_live_changes() {
        let (driver, rx) = control_peer(ProviderKind::Antigravity, true);
        let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(next(), DriverEvent::Connected { .. }));
        let adjusted = || {
            assert!(matches!(
                next(),
                DriverEvent::AccessModeAdjusted {
                    requested: RuntimeMode::Auto,
                    effective: RuntimeMode::AutoAcceptEdits,
                }
            ))
        };
        adjusted();
        assert!(driver.apply_options(SessionOptions {
            mode: RuntimeMode::Auto,
            model: Some("valid".into()),
            reasoning_effort: None,
            service_tier: None,
            context_window: None,
        }));
        adjusted();
    }

    #[cfg(unix)]
    #[test]
    fn restore_or_mode_failure_never_connects_or_sends_the_queued_prompt() {
        for (provider, restore, reason) in [
            (ProviderKind::Cursor, true, "history unavailable"),
            (ProviderKind::Fx, false, "mode denied"),
        ] {
            let (driver, rx) = control_peer(provider, restore);
            driver.prompt("must not be sent".into());
            let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let event = next();
            assert!(
                matches!(&event, DriverEvent::Error(message) if message.contains(reason)),
                "{event:?}"
            );
            assert!(matches!(next(), DriverEvent::ProcessExited));
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_the_provider_can_acknowledge_options_and_steers() {
        let (driver, rx) = control_peer(ProviderKind::Cursor, false);
        let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(next(), DriverEvent::Connected { .. }));
        let options = |model: &str| SessionOptions {
            mode: RuntimeMode::Ask,
            model: Some(model.into()),
            reasoning_effort: None,
            service_tier: None,
            context_window: None,
        };
        assert!(driver.apply_options(options("valid")));
        assert!(!driver.apply_options(options("invalid")));
        assert!(!driver.apply_options(options("invalid")));
        for order in ["AB", "BA"] {
            driver.prompt(order.into());
            assert!(matches!(next(), DriverEvent::TurnStarted));
            driver.steer("B".into());
            assert!(matches!(next(), DriverEvent::SteerRejected {message, ..} if message == "B"));
            assert!(matches!(
                next(),
                DriverEvent::TurnFinished { success: true, .. }
            ));
        }
        for provider in [ProviderKind::Kimi, ProviderKind::Fx] {
            let (driver, rx) = control_peer_with_cursor(
                provider,
                Some(ProviderResumeCursor::from_session_id(
                    provider,
                    "route".into(),
                )),
                None,
            );
            assert!(!driver.supports_steer());
            let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(matches!(next(), DriverEvent::Connected { .. }));
            driver.prompt("AB".into());
            assert!(matches!(next(), DriverEvent::TurnStarted));
            driver.steer("B".into());
            assert!(
                matches!(next(), DriverEvent::SteerRejected { message, reason }
                if message == "B" && reason.contains("does not support steering"))
            );
        }
    }

    #[test]
    fn cursor_advertises_both_child_dialects_without_losing_the_model_picker() {
        let request = serde_json::to_value(live_initialize_request(ProviderKind::Cursor)).unwrap();
        let caps = &request["clientCapabilities"];
        assert!(caps["subagents"].is_object());
        assert!(caps["_meta"]["subagents"].is_object());
        assert_eq!(caps["_meta"]["parameterizedModelPicker"], true);
        let other = serde_json::to_value(live_initialize_request(ProviderKind::Kimi)).unwrap();
        assert!(other["clientCapabilities"]["subagents"].is_object());
        assert!(
            other
                .pointer("/clientCapabilities/_meta/subagents")
                .is_none()
        );
    }

    #[test]
    fn fx_agent_report_updates_the_delegation_after_the_dispatch_ack() {
        use crate::model::BackgroundWorkEvent;
        let (events, received) = crossbeam_channel::unbounded();
        let mut state = AcpStreamState {
            root_id: Some("root".into()),
            ..Default::default()
        };
        for update in [
            json!({"sessionUpdate":"tool_call","toolCallId":"t","name":"subagent","title":"reviewer · Test","rawInput":{"request":{"agent":"reviewer","action":"message","message":"Test"}}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"t","title":"sent to reviewer · Test","status":"completed"}),
            json!({"sessionUpdate":"tool_call","toolCallId":"subagent:reviewer:bash","title":"reviewer: run tests"}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed","content":[{"type":"content","content":{"type":"text","text":"report"}}]}),
        ] {
            handle_acp_notification(
                ProviderKind::Fx,
                json!({"sessionId":"root","update":update}),
                &events,
                &mut state,
            )
            .unwrap();
        }
        let trace: Vec<_> = received.try_iter().collect();
        assert!(matches!(trace.as_slice(),[
            DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(child)),
            DriverEvent::RichActivity(_),DriverEvent::RichActivity(_),
            DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta{key,..}),
            DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta{delta:report,..}),
            DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(end)),DriverEvent::RichActivity(_),
        ] if child.key==*key && child.key==end.key && child.command.as_deref()==Some("Test") && report=="report" && end.output.is_none() && !child.can_stop));
    }

    #[test]
    fn antigravity_delegation_groups_children_without_duplicating_the_batch_result() {
        use crate::model::BackgroundWorkEvent;
        let (events, received) = crossbeam_channel::unbounded();
        let mut state = AcpStreamState {
            root_id: Some("root".into()),
            ..Default::default()
        };
        for update in [
            json!({"sessionUpdate":"tool_call","toolCallId":"t","name":"invoke_subagent","title":"Spawn","rawInput":{"Subagents":[{"Prompt":"test","TypeName":"test"},{"Role":"review","Prompt":"review"}]}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed","content":[{"type":"content","content":{"type":"text","text":"batch ack"}}]}),
        ] {
            handle_acp_notification(
                ProviderKind::Antigravity,
                json!({"sessionId":"root","update":update}),
                &events,
                &mut state,
            )
            .unwrap();
        }
        let trace: Vec<_> = received.try_iter().collect();
        assert!(matches!(trace.as_slice(),[
            DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(a)),DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(b)), DriverEvent::RichActivity(_),
            DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(first)),DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(second)),DriverEvent::RichActivity(_),
        ] if a.key!=b.key && a.key==first.key && b.key==second.key && first.output.is_none() && second.output.is_none()));
    }

    #[test]
    fn acp_subagents_are_scoped_and_cancellation_requires_explicit_child_capability() {
        use crate::model::BackgroundWorkEvent;
        for provider in [
            ProviderKind::Cursor,
            ProviderKind::Antigravity,
            ProviderKind::Kimi,
            ProviderKind::Fx,
            ProviderKind::Grok,
        ] {
            let (events, received) = crossbeam_channel::unbounded();
            let mut state = AcpStreamState {
                root_id: Some("main".into()),
                ..Default::default()
            };
            for (session, update) in [
                (
                    "main",
                    json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"A"}}),
                ),
                (
                    "main",
                    json!({"sessionUpdate":"subagent_update","sessionId":"c","title":"Worker","state":{"state":"running"},"capabilities":{"cancel":{}}}),
                ),
                (
                    "c",
                    json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"private child"}}),
                ),
                (
                    "c",
                    json!({"sessionUpdate":"tool_call","toolCallId":"call","title":"Read file","kind":"read"}),
                ),
                (
                    "c",
                    json!({"sessionUpdate":"subagent_update","sessionId":"nested","title":"Nested","state":{"state":"running"}}),
                ),
                (
                    "c",
                    json!({"sessionUpdate":"subagent_update","sessionId":"main","capabilities":{"cancel":{}}}),
                ),
                (
                    "other",
                    json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"unrelated"}}),
                ),
                (
                    "main",
                    json!({"sessionUpdate":"subagent_update","sessionId":"c","capabilities":null}),
                ),
                (
                    "main",
                    json!({"sessionUpdate":"subagent_update","sessionId":"c","state":{"state":"idle","stopReason":"cancelled"}}),
                ),
                (
                    "main",
                    json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"B"}}),
                ),
            ] {
                handle_acp_notification(
                    provider,
                    json!({"sessionId":session,"update":update}),
                    &events,
                    &mut state,
                )
                .unwrap();
            }
            let trace: Vec<_> = received.try_iter().collect();
            assert!(
                matches!(trace.as_slice(),[
                DriverEvent::TextDelta(a),
                DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(child)),
                DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta{key,delta}),
                DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta{delta:tool,..}),
                DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(nested)),
                DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(revoked)),
                DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(stopped)),
                DriverEvent::TextDelta(b),
            ] if a=="A" && b=="B" && child.can_stop && child.control_id.as_deref()==Some("c")
               && key.provider_id=="c" && delta=="private child" && tool.contains("Read file")
               && nested.parent_id.as_deref()==Some("c") && !nested.can_stop
               && revoked.title=="Worker" && !revoked.can_stop && stopped.status==BackgroundWorkStatus::Stopped),
                "{trace:?}"
            );
            assert!(!state.children.contains_key("main"));
        }
    }

    #[test]
    fn acp_legacy_cursor_and_grok_updates_route_by_their_native_ids() {
        use crate::model::BackgroundWorkEvent;
        for (provider, start, finish) in [
            (
                ProviderKind::Cursor,
                json!({"sessionUpdate":"subagent_spawned","subagentSessionId":"c","name":"explorer","task":"inspect","capabilities":{},"_meta":{"cursor":{"toolCallId":"task"}}}),
                json!({"sessionUpdate":"subagent_state_update","subagentSessionId":"c","state":"completed"}),
            ),
            (
                ProviderKind::Grok,
                json!({"sessionUpdate":"subagent_spawned","subagent_id":"c","description":"inspect","subagent_type":"explorer"}),
                json!({"sessionUpdate":"subagent_finished","subagent_id":"c","status":"success","output":"done<subagent_meta>secret</subagent_meta>"}),
            ),
        ] {
            let (events, received) = crossbeam_channel::unbounded();
            let mut state = AcpStreamState {
                root_id: Some("main".into()),
                grok_cancel: true,
                ..Default::default()
            };
            for update in [start, finish] {
                handle_acp_notification(
                    provider,
                    json!({"sessionId":"main","update":update}),
                    &events,
                    &mut state,
                )
                .unwrap();
            }
            let trace: Vec<_> = received.try_iter().collect();
            assert!(matches!(trace.as_slice(),[
                DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(child)),
                DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(end)),
            ] if child.key.provider_id=="c" && child.role.as_deref()==Some("explorer") && child.can_stop==(provider==ProviderKind::Grok) && !end.can_stop && end.status==BackgroundWorkStatus::Completed
            && if provider==ProviderKind::Grok {end.output.as_deref()==Some("done")} else {end.origin_activity_id.as_deref()==Some("task")}));
        }
    }

    #[test]
    fn acp_load_recovers_only_ownership_and_resume_waits_for_success() {
        use crate::model::BackgroundWorkEvent;
        let provider = ProviderKind::Cursor;
        let (events, received) = crossbeam_channel::unbounded();
        let mut state = AcpStreamState {
            root_id: Some("root".into()),
            resume_updates: Some(Vec::new()),
            ..Default::default()
        };
        let registration = json!({"sessionId":"root","update":{
            "sessionUpdate":"subagent_update","sessionId":"c","title":"worker",
            "state":{"state":"running"},"capabilities":{"cancel":{}}
        }});
        let text = json!({"sessionId":"c","update":{
            "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"child"}
        }});
        state
            .receive(provider, registration.clone(), false, &events)
            .unwrap();
        state
            .receive(provider, text.clone(), false, &events)
            .unwrap();
        assert!(received.is_empty());
        assert!(!state.accepts_interaction("root"));
        assert!(!state.accepts_interaction("c"));
        assert!(!state.accepts_question(&json!({}), &json!({})));
        state.attach(provider, "root".into(), &events).unwrap();
        assert!(state.accepts_interaction("root"));
        assert!(state.accepts_interaction("c"));
        assert!(!state.accepts_interaction("foreign"));
        assert!(state.accepts_question(&json!({}), &json!({})));
        assert!(!state.accepts_question(&json!({"sessionId":"foreign"}), &json!({})));
        assert!(!state.accepts_question(&json!({}), &json!({"sessionId":123})));
        assert!(
            matches!(received.try_iter().collect::<Vec<_>>().as_slice(), [
            DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(child)),
            DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta{delta,..})
        ] if child.can_stop && delta=="child")
        );

        let mut state = AcpStreamState {
            root_id: Some("root".into()),
            ..Default::default()
        };
        state
            .receive(provider, registration, true, &events)
            .unwrap();
        state.receive(provider, text, true, &events).unwrap();
        state.attach(provider, "root".into(), &events).unwrap();
        assert!(received.is_empty());
        assert!(!state.accepts_interaction("c"));
        state
            .receive(
                provider,
                json!({"sessionId":"root","update":{
                    "sessionUpdate":"subagent_update","sessionId":"c","state":{"state":"running"}
                }}),
                false,
                &events,
            )
            .unwrap();
        assert!(matches!(received.try_recv().unwrap(),
            DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(child))
                if !child.can_stop && child.title=="worker"
        ));
        assert!(state.accepts_interaction("c"));
    }

    #[test]
    fn grok_spawn_results_are_scoped_and_hide_private_markers() {
        use crate::model::BackgroundWorkEvent;
        let (events, received) = crossbeam_channel::unbounded();
        let mut state = AcpStreamState {
            root_id: Some("main".into()),
            grok_cancel: true,
            ..Default::default()
        };
        for update in [
            json!({"sessionUpdate":"tool_call","toolCallId":"t","name":"spawn_subagent","title":"Delegate","rawInput":{"prompt":"review"}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed","rawOutput":{"type":"SubagentCompleted","subagent_id":"c","output":"report<subagent_meta>secret</subagent_meta>"},"content":[{"type":"content","content":{"type":"text","text":"report<subagent_result>secret</subagent_result>"}}]}),
            json!({"sessionUpdate":"tool_call","toolCallId":"o","name":"shell","title":"ordinary","status":"completed","rawOutput":{"type":"Text","text":"subagent_id: fake"}}),
        ] {
            handle_acp_notification(
                ProviderKind::Grok,
                json!({"sessionId":"main","update":update}),
                &events,
                &mut state,
            )
            .unwrap();
        }
        let trace = received.try_iter().collect::<Vec<_>>();
        assert!(matches!(trace.as_slice(), [
            DriverEvent::RichActivity(_),
            DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(item)),
            DriverEvent::RichActivity(parent), DriverEvent::RichActivity(_),
        ] if item.key.provider_id == "c" && item.status == BackgroundWorkStatus::Completed
            && item.command.as_deref()==Some("review") && item.output.as_deref()==Some("report")
            && !item.can_stop && !parent.output.as_deref().unwrap_or_default().contains("secret")
        ));
        assert!(!state.children.contains_key("fake"));
    }

    #[test]
    fn acp_session_message_replaces_only_the_child_latest_update() {
        use crate::model::BackgroundWorkEvent;
        let (events, received) = crossbeam_channel::unbounded();
        let mut state = AcpStreamState {
            root_id: Some("root".into()),
            ..Default::default()
        };
        for (session, update) in [
            (
                "root",
                json!({"sessionUpdate":"subagent_update","sessionId":"c","state":{"state":"running"}}),
            ),
            (
                "c",
                json!({"sessionUpdate":"session_message","messageId":"m","senderSessionId":"root","content":[{"type":"text","text":"first"}]}),
            ),
            (
                "c",
                json!({"sessionUpdate":"session_message","messageId":"m","content":[{"type":"text","text":"revised"}]}),
            ),
            (
                "c",
                json!({"sessionUpdate":"session_message","messageId":"m","recipientSessionId":"c"}),
            ),
        ] {
            handle_acp_notification(
                ProviderKind::Cursor,
                json!({"sessionId":session,"update":update}),
                &events,
                &mut state,
            )
            .unwrap();
        }
        assert!(
            matches!(received.try_iter().collect::<Vec<_>>().as_slice(), [
            DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(_)),
            DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(first)),
            DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(next)),
        ] if first.detail.as_deref()==Some("first") && next.detail.as_deref()==Some("revised") && next.key==first.key)
        );
    }

    #[test]
    fn kimi_agent_task_is_correlated_by_tool_id_after_its_title_changes() {
        use crate::model::BackgroundWorkEvent;
        let (events, received) = crossbeam_channel::unbounded();
        let mut state = AcpStreamState {
            root_id: Some("root".into()),
            ..Default::default()
        };
        for update in [
            json!({"sessionUpdate":"tool_call","toolCallId":"t","title":"Agent","rawInput":{"description":"review","prompt":"review my changes"}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"t","title":"done","status":"completed","content":[{"type":"content","content":{"type":"text","text":"done"}}]}),
        ] {
            handle_acp_notification(
                ProviderKind::Kimi,
                json!({"sessionId":"root","update":update}),
                &events,
                &mut state,
            )
            .unwrap();
        }
        let trace: Vec<_> = received.try_iter().collect();
        assert!(matches!(trace.as_slice(),[
            DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(child)),
            DriverEvent::RichActivity(_),
            DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(end)),
            DriverEvent::RichActivity(_),
        ] if child.command.as_deref()==Some("review my changes") && end.output.as_deref()==Some("done") && !child.can_stop));
    }

    use agent_client_protocol::v1::schema::{
        SessionConfigSelectOption, SessionMode, SessionModeState, ToolCallUpdate,
        ToolCallUpdateFields,
    };

    fn select_config_option(
        id: &str,
        category: SessionConfigOptionCategory,
        current: &str,
        values: &[&str],
    ) -> SessionConfigOption {
        SessionConfigOption::select(
            id.to_owned(),
            id.to_owned(),
            current.to_owned(),
            values
                .iter()
                .map(|value| SessionConfigSelectOption::new((*value).to_owned(), *value))
                .collect::<Vec<_>>(),
        )
        .category(category)
    }

    #[test]
    fn cursor_question_response_uses_native_scalar_and_array_answers() {
        let params = json!({
            "toolCallId": "ask-1",
            "questions": [
                {
                    "id": "scope",
                    "prompt": "Which scope?",
                    "options": [{"id": "workspace", "label": "Workspace"}]
                },
                {
                    "id": "checks",
                    "prompt": "Which checks?",
                    "options": [
                        {"id": "tests", "label": "Tests"},
                        {"id": "lint", "label": "Lint"}
                    ],
                    "allowMultiple": true
                }
            ]
        });

        let questions = cursor_user_input_questions(&params);
        assert_eq!(questions.len(), 2);
        assert!(!questions[0].multi_select);
        assert!(questions[1].multi_select);

        let response = cursor_user_input_response(
            &params,
            &[
                UserInputAnswer {
                    question_id: "scope".into(),
                    answers: vec!["Workspace".into()],
                },
                UserInputAnswer {
                    question_id: "checks".into(),
                    answers: vec!["Tests".into(), "Lint".into()],
                },
            ],
        );
        assert_eq!(
            response.pointer("/answers/scope"),
            Some(&json!("Workspace"))
        );
        assert_eq!(
            response.pointer("/answers/checks"),
            Some(&json!(["Tests", "Lint"]))
        );
    }

    #[test]
    fn grok_question_response_keeps_native_labels_and_annotates_custom_text() {
        let params = json!({
            "sessionId": "session-1",
            "toolCallId": "tool-1",
            "mode": "default",
            "questions": [
                {
                    "id": "environment",
                    "question": "Where should this deploy?",
                    "options": [{"label": "Preview", "preview": "Deploy to preview"}],
                    "multiSelect": false
                },
                {
                    "id": "notes",
                    "question": "Anything else?",
                    "options": [{"label": "No"}],
                    "multiSelect": false
                }
            ]
        });
        let response = xai_user_input_response(
            &params,
            &[
                UserInputAnswer {
                    question_id: "environment".into(),
                    answers: vec!["Preview".into()],
                },
                UserInputAnswer {
                    question_id: "notes".into(),
                    answers: vec!["Use the EU region".into()],
                },
            ],
        );

        assert_eq!(response["outcome"], "accepted");
        assert_eq!(
            response.pointer("/answers/Where should this deploy?/0"),
            Some(&json!("Preview"))
        );
        assert_eq!(
            response.pointer("/answers/Anything else?/0"),
            Some(&json!("Other"))
        );
        assert_eq!(
            response.pointer("/annotations/Where should this deploy?/preview"),
            Some(&json!("Deploy to preview"))
        );
        assert_eq!(
            response.pointer("/annotations/Anything else?/notes"),
            Some(&json!("Use the EU region"))
        );
    }

    #[test]
    fn legacy_read_only_sessions_return_to_the_advertised_agent_mode() {
        let modes = SessionModeState::new(
            "plan",
            vec![
                SessionMode::new("agent", "Agent"),
                SessionMode::new("plan", "Plan"),
            ],
        );

        assert_eq!(
            desired_access_mode(ProviderKind::Cursor, Some(&modes), RuntimeMode::FullAccess)
                .map(|mode| mode.to_string()),
            Some("agent".to_owned())
        );
    }

    #[test]
    fn fx_access_mode_selects_ask_or_code() {
        let modes = SessionModeState::new(
            "code",
            vec![
                SessionMode::new("ask", "Ask before sensitive actions"),
                SessionMode::new("code", "Review sensitive actions automatically"),
            ],
        );
        assert_eq!(
            desired_access_mode(ProviderKind::Fx, Some(&modes), RuntimeMode::Ask)
                .map(|mode| mode.to_string()),
            Some("ask".to_owned())
        );
        assert_eq!(
            desired_access_mode(ProviderKind::Fx, Some(&modes), RuntimeMode::AutoAcceptEdits)
                .map(|id| id.to_string()),
            Some("ask".into())
        );
        assert!(
            desired_access_mode(ProviderKind::Fx, Some(&modes), RuntimeMode::FullAccess).is_none()
        );
        let unsupported = SessionModeState::new("code", vec![SessionMode::new("code", "Code")]);
        assert!(
            effective_access_mode(ProviderKind::Fx, Some(&unsupported), None, RuntimeMode::Ask)
                .is_err()
        );
    }

    #[test]
    fn fx_launches_its_documented_acp_subcommand() {
        let launch = launch_for(ProviderKind::Fx, RuntimeMode::Ask, None).unwrap();
        assert_eq!(launch.args, ["acp"]);
        assert!(launch.env.is_empty());
    }

    #[test]
    fn antigravity_launch_and_modes_match_native_cli_postures() {
        let ask = launch_for(ProviderKind::Antigravity, RuntimeMode::Ask, None).unwrap();
        assert_eq!(ask.args, ["acp"]);
        let full = launch_for(ProviderKind::Antigravity, RuntimeMode::FullAccess, None).unwrap();
        assert_eq!(full.args, ["acp", "--dangerously-skip-permissions"]);

        let modes = SessionModeState::new(
            "default",
            vec![
                SessionMode::new("default", "Default"),
                SessionMode::new("accept-edits", "Accept edits"),
                SessionMode::new("auto", "Auto"),
                SessionMode::new("plan", "Plan"),
            ],
        );
        assert!(
            desired_access_mode(ProviderKind::Antigravity, Some(&modes), RuntimeMode::Ask)
                .is_none()
        );
        assert_eq!(
            desired_access_mode(
                ProviderKind::Antigravity,
                Some(&modes),
                RuntimeMode::AutoAcceptEdits,
            )
            .map(|mode| mode.to_string()),
            Some("accept-edits".to_owned())
        );
        assert_eq!(
            desired_access_mode(ProviderKind::Antigravity, Some(&modes), RuntimeMode::Auto)
                .map(|mode| mode.to_string()),
            Some("auto".to_owned())
        );

        let no_sandbox_modes = SessionModeState::new(
            "default",
            vec![
                SessionMode::new("default", "Default"),
                SessionMode::new("accept-edits", "Accept edits"),
            ],
        );
        let target = desired_access_mode(
            ProviderKind::Antigravity,
            Some(&no_sandbox_modes),
            RuntimeMode::Auto,
        );
        assert_eq!(
            target.as_ref().map(|mode| mode.to_string()),
            Some("accept-edits".to_owned())
        );
        assert_eq!(
            effective_access_mode(
                ProviderKind::Antigravity,
                Some(&no_sandbox_modes),
                target.as_ref(),
                RuntimeMode::Auto,
            )
            .unwrap(),
            RuntimeMode::AutoAcceptEdits
        );
    }

    #[test]
    fn antigravity_model_selection_handles_base_and_suffixed_slugs() {
        let option = select_config_option(
            "model",
            SessionConfigOptionCategory::Model,
            "gemini-4-neon",
            &["gemini-4-neon", "claude-opus-5-5", "gpt-oss-120b-medium"],
        );
        assert_eq!(
            antigravity_model_and_effort(&option, "gemini-4-neon"),
            Some(("gemini-4-neon", None))
        );
        assert_eq!(
            antigravity_model_and_effort(&option, "gemini-4-neon-xhigh"),
            Some(("gemini-4-neon", Some("xhigh")))
        );
        assert_eq!(
            antigravity_model_and_effort(&option, "gpt-oss-120b-medium"),
            Some(("gpt-oss-120b-medium", None))
        );
        assert_eq!(
            reasoning_effort_config_id(ProviderKind::Antigravity),
            "thought_level"
        );
    }

    #[test]
    fn antigravity_tool_activity_extracts_acp_diff_and_cleans_parent_relative_title() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = AcpStreamState::default();
        let update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_edit_1",
            "name": "edit_file",
            "status": "completed",
            "kind": "edit",
            "title": "File ../../../../../../../tmp/demo.txt",
            "locations": [{"path": "/tmp/demo.txt"}],
            "rawInput": {"Path": "/tmp/demo.txt", "Target": "alpha", "Replacement": "beta"},
            "content": [{"type": "diff", "path": "/tmp/demo.txt", "oldText": "alpha\n", "newText": "beta\n"}]
        });
        tool_activity(&update, &tx, &mut state);
        let DriverEvent::RichActivity(item) = rx.recv().unwrap() else {
            panic!("expected RichActivity");
        };
        assert_eq!(item.title, "/tmp/demo.txt");
        assert_eq!(item.tool_name.as_deref(), Some("edit_file"));
        assert_eq!(item.file_changes.len(), 1);
        assert_eq!(item.file_changes[0].path, "/tmp/demo.txt");
        assert_eq!(item.file_changes[0].additions, Some(1));
        assert_eq!(item.file_changes[0].deletions, Some(1));
    }

    #[test]
    fn fx_model_option_ignores_provider_selector_in_same_category() {
        let provider = select_config_option(
            "provider",
            SessionConfigOptionCategory::Model,
            "gateway",
            &["gateway", "codex", "grok"],
        );
        let model = select_config_option(
            "model",
            SessionConfigOptionCategory::Model,
            "openai/gpt-5.6-sol",
            &["openai/gpt-5.6-sol", "anthropic/claude-sonnet-5"],
        );

        assert_eq!(
            fx_model_option(&[provider, model]).map(|option| option.id.to_string()),
            Some("model".to_owned())
        );
    }

    #[test]
    fn fx_gateway_model_selects_the_gateway_route_first() {
        let provider = select_config_option(
            "provider",
            SessionConfigOptionCategory::Model,
            "codex",
            &["gateway", "codex", "grok"],
        );
        let model = select_config_option(
            "model",
            SessionConfigOptionCategory::Model,
            "gpt-5.6-luna",
            &["gpt-5.6-sol", "gpt-5.6-luna"],
        );
        let options = [provider, model];

        let (option, value) =
            fx_model_provider_switch(&options, "openai/gpt-5.6-luna-fast").unwrap();
        assert_eq!(option.id.to_string(), "provider");
        assert_eq!(value, "gateway");
    }

    #[test]
    fn cursor_model_aliases_resolve_to_advertised_parameterized_picker_values() {
        let option = select_config_option(
            "model",
            SessionConfigOptionCategory::Model,
            "default",
            &["default", "grok-4.6", "composer-2.5", "claude-sonnet-4-6"],
        );

        assert_eq!(
            cursor_model_selection(&option, "auto"),
            Some(CursorModelSelection {
                value: "default".into(),
                suffix: String::new(),
            })
        );
        assert_eq!(
            cursor_model_selection(&option, "composer-2.5"),
            Some(CursorModelSelection {
                value: "composer-2.5".into(),
                suffix: String::new(),
            })
        );
        assert_eq!(
            cursor_model_selection(&option, "cursor-grok-4.6-xhigh-fast"),
            Some(CursorModelSelection {
                value: "grok-4.6".into(),
                suffix: "xhigh-fast".into(),
            })
        );
        assert_eq!(
            cursor_model_selection(&option, "claude-4.6-sonnet-medium-thinking"),
            Some(CursorModelSelection {
                value: "claude-sonnet-4-6".into(),
                suffix: "medium-thinking".into(),
            })
        );
    }

    #[test]
    fn cursor_model_suffix_selects_dynamic_effort_thinking_and_fast_options() {
        let selection = CursorModelSelection {
            value: "claude-opus-5".into(),
            suffix: "thinking-extra-high-fast".into(),
        };
        let effort = select_config_option(
            "effort",
            SessionConfigOptionCategory::ThoughtLevel,
            "high",
            &["low", "medium", "high", "xhigh"],
        );
        let extra_high = select_config_option(
            "reasoning",
            SessionConfigOptionCategory::ThoughtLevel,
            "high",
            &["low", "medium", "high", "extra-high"],
        );
        let context = select_config_option(
            "context",
            SessionConfigOptionCategory::ModelConfig,
            "272k",
            &["272k", "1m"],
        );

        assert_eq!(
            cursor_desired_effort_value(&effort, &selection, None).as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            cursor_desired_effort_value(&extra_high, &selection, Some("xhigh")).as_deref(),
            Some("extra-high")
        );
        assert_eq!(cursor_desired_thinking(&selection, None), Some(true));
        assert_eq!(cursor_desired_fast(&selection, None), Some(true));
        assert_eq!(
            cursor_desired_effort_value(&effort, &selection, Some("low")).as_deref(),
            Some("low")
        );
        assert_eq!(
            cursor_desired_fast(&selection, Some("default")),
            Some(false)
        );
        assert_eq!(
            cursor_desired_context_value(&context, Some("1m")).as_deref(),
            Some("1m")
        );
        assert_eq!(
            cursor_desired_thinking(&selection, Some("none")),
            Some(false)
        );
    }

    #[test]
    fn cursor_prefers_model_option_effort_over_thought_level() {
        let thought = select_config_option(
            "reasoning",
            SessionConfigOptionCategory::ThoughtLevel,
            "high",
            &["low", "medium", "high"],
        );
        let effort = select_config_option(
            "effort",
            SessionConfigOptionCategory::Other("model_option".into()),
            "max",
            &["low", "medium", "high", "max"],
        );
        let options = [thought, effort];
        let selected = find_cursor_effort_option(&options).unwrap();
        assert_eq!(selected.id.to_string(), "effort");
    }

    #[test]
    fn steer_receipts_do_not_replace_the_primary_result_in_either_order() {
        for steer_first in [false, true] {
            for failed in [false, true] {
                let mut pending = PendingPrompts::default();
                let (events, rx) = crate::driver::test_event_channel();
                for id in ["A", "B"] {
                    pending.requests.push(PendingPrompt {
                        request_id: RequestId::Str(id.into()),
                        extension_id: None,
                        session_id: "s".into(),
                        steer: (id == "B").then(|| id.into()),
                    });
                }
                let primary = if failed {
                    Err(agent_client_protocol::Error::new(-32603, "primary error"))
                } else {
                    Ok(PromptResponse::new(StopReason::EndTurn))
                };
                let busy = Err(agent_client_protocol::Error::new(-32000, "busy"));
                let mut replies = [("A", primary), ("B", busy)];
                if steer_first {
                    replies.reverse();
                }
                for (index, (id, reply)) in replies.into_iter().enumerate() {
                    let result = pending.settle(&RequestId::Str(id.into()), reply, &events);
                    assert_eq!(result.is_some(), index == 1);
                    if let Some(result) = result {
                        assert_eq!(finish_prompt(result, None, &events), !failed);
                    }
                }
                assert!(
                    matches!(rx.try_recv(), Ok(DriverEvent::SteerRejected { message, .. }) if message == "B")
                );
                if failed {
                    assert!(
                        matches!(rx.try_recv(), Ok(DriverEvent::Error(error)) if error.contains("primary error"))
                    );
                }
                assert!(
                    matches!(rx.try_recv(), Ok(DriverEvent::TurnFinished { success, .. }) if success != failed)
                );
                assert!(rx.try_recv().is_err());
            }
        }
    }

    #[test]
    fn late_grok_completion_cannot_acknowledge_a_pending_steer() {
        let requests = Mutex::new(PendingPrompts::default());
        let (events, rx) = crate::driver::test_event_channel();
        for id in ["a", "b"] {
            requests.lock().requests.push(PendingPrompt {
                request_id: RequestId::Str(id.into()),
                extension_id: Some(id.into()),
                session_id: "s".into(),
                steer: (id == "b").then(|| id.into()),
            });
        }
        assert!(
            requests
                .lock()
                .settle(
                    &RequestId::Str("a".into()),
                    Ok(PromptResponse::new(StopReason::EndTurn)),
                    &events,
                )
                .is_none()
        );
        for notification in [
            json!({"sessionId":"s"}),
            json!({"sessionId":"s","requestId":"a"}),
        ] {
            assert!(finish_xai_prompt_complete(&notification, &requests, &events).is_none());
        }
        assert!(rx.try_recv().is_err());
        assert_eq!(
            finish_xai_prompt_complete(
                &json!({"sessionId":"s","requestId":"b"}),
                &requests,
                &events
            ),
            Some("s".into())
        );
        assert!(
            matches!(rx.try_recv(), Ok(DriverEvent::SteerAccepted { message }) if message == "b")
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(DriverEvent::TurnFinished { success: true, .. })
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn xai_prompt_complete_settles_a_missing_standard_response_once() {
        let requests = Mutex::new(PendingPrompts::default());
        let request_id = RequestId::Str("sdk-request".into());
        requests.lock().requests.push(PendingPrompt {
            request_id: request_id.clone(),
            extension_id: Some("launcher-prompt".into()),
            session_id: "grok-session".into(),
            steer: None,
        });
        let (events, event_rx) = crate::driver::test_event_channel();

        assert_eq!(
            finish_xai_prompt_complete(
                &json!({
                    "sessionId": "grok-session",
                    "promptId": "launcher-prompt",
                    "stopReason": "end_turn"
                }),
                &requests,
                &events,
            ),
            Some("grok-session".into())
        );
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::TurnFinished {
                success: true,
                summary: None
            }
        ));
        assert!(requests.lock().remove(&request_id).is_none());
        assert!(event_rx.try_recv().is_err());
    }

    /// Kimi ends a failed turn with `end_turn` and no content at all, so the
    /// provider's own record is the only thing that can name the cause.
    #[test]
    fn a_recovered_provider_failure_overrides_a_clean_stop_reason() {
        let (events, event_rx) = crossbeam_channel::unbounded();

        assert!(!finish_prompt(
            Ok(PromptResponse::new(StopReason::EndTurn)),
            Some("402 membership inactive".to_owned()),
            &events
        ));

        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::Error(message) if message == "402 membership inactive"
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::TurnFinished {
                success: false,
                summary: None
            }
        ));
    }

    #[test]
    fn typed_prompt_response_settles_the_turn() {
        let (events, event_rx) = crossbeam_channel::unbounded();
        assert!(finish_prompt(
            Ok(PromptResponse::new(StopReason::EndTurn)),
            None,
            &events
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::TurnFinished {
                success: true,
                summary: None
            }
        ));
    }

    #[test]
    fn typed_updates_preserve_text_reasoning_and_correlated_tools() {
        let (events, event_rx) = crossbeam_channel::unbounded();
        let mut state = AcpStreamState::default();
        let updates = [
            json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"thinking"}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"call_1","title":"read","kind":"read","status":"pending","rawInput":{}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"call_1","status":"completed","title":"fixture.txt","content":[{"type":"content","content":{"type":"text","text":"launcher probe fixture"}}]}),
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"OK"}}),
            json!({"sessionUpdate":"usage_update","used":9677,"size":500000}),
        ];
        for update in updates {
            let update = serde_json::from_value(update).unwrap();
            handle_session_update(
                ProviderKind::Cursor,
                SessionNotification::new("s", update),
                &events,
                &mut state,
            )
            .unwrap();
        }

        let seen = event_rx.try_iter().collect::<Vec<_>>();
        assert!(matches!(&seen[0], DriverEvent::ReasoningDelta(text) if text == "thinking"));
        assert!(matches!(&seen[1], DriverEvent::RichActivity(item)
                if item.kind == ActivityKind::FileRead && !item.complete));
        assert!(matches!(&seen[2], DriverEvent::RichActivity(item)
                if item.complete
                    && item.title == "fixture.txt"
                    && item.output.as_deref().is_some_and(|output| output.contains("launcher probe fixture"))));
        assert!(matches!(&seen[3], DriverEvent::TextDelta(text) if text == "OK"));
        assert!(matches!(
            &seen[4],
            DriverEvent::UsageUpdated {
                context_tokens: Some(9677),
                context_window: Some(500000),
            }
        ));
    }

    #[test]
    fn fx_context_notices_do_not_become_assistant_text() {
        let (events, event_rx) = crossbeam_channel::unbounded();
        let mut state = AcpStreamState::default();
        for text in [
            "[context] skill catalog omitted 19 entries",
            "skill discovery warning: candidate was skipped",
            "Hi! How can I help?",
            "[context] is ordinary text after the answer starts",
        ] {
            let update = serde_json::from_value(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": text}
            }))
            .unwrap();
            handle_session_update(
                ProviderKind::Fx,
                SessionNotification::new("s", update),
                &events,
                &mut state,
            )
            .unwrap();
        }

        let seen = event_rx.try_iter().collect::<Vec<_>>();
        assert_eq!(seen.len(), 2);
        assert!(matches!(&seen[0], DriverEvent::TextDelta(text) if text == "Hi! How can I help?"));
        assert!(matches!(&seen[1], DriverEvent::TextDelta(text) if text.starts_with("[context]")));
        assert!(state.produced_content);
    }

    #[test]
    fn grok_launch_passes_reasoning_effort_before_stdio() {
        let launch = launch_for(ProviderKind::Grok, RuntimeMode::Ask, Some("xhigh")).unwrap();
        assert_eq!(
            launch.args,
            ["agent", "--reasoning-effort", "xhigh", "stdio"]
        );
        let bare = launch_for(ProviderKind::Grok, RuntimeMode::Ask, None).unwrap();
        assert_eq!(bare.args, ["agent", "stdio"]);
    }

    #[test]
    fn grok_set_model_includes_reasoning_effort_meta() {
        let params = set_model_params(
            &SessionId::new("sess"),
            "grok-4.6",
            Some("xhigh"),
            ProviderKind::Grok,
        );
        assert_eq!(params["modelId"], "grok-4.6");
        assert_eq!(params["_meta"]["reasoningEffort"], "xhigh");
    }

    #[test]
    fn permission_reason_preserves_the_agents_explanation() {
        let tool_call = ToolCallUpdate::new(
            "tool-1",
            serde_json::from_value::<ToolCallUpdateFields>(json!({
                "title": "rm -rf build",
                "kind": "execute",
                "content": [
                    {"type":"content","content":{"type":"text","text":"Not in allowlist: rm"}}
                ]
            }))
            .unwrap(),
        );
        let request = RequestPermissionRequest::new("s", tool_call, Vec::new());
        let params = serde_json::to_value(request).unwrap();
        assert_eq!(
            permission_reason(&params).as_deref(),
            Some("Not in allowlist: rm")
        );
    }

    #[cfg(unix)]
    #[test]
    fn acp_sdk_resume_fallback_suppresses_replay_and_preserves_permission_order() {
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (events, rx) = crate::driver::test_event_channel();
        let driver = AcpDriver::start(
            ProviderKind::Cursor,
            DriverStartOptions {
                binary: cwd.join("src/driver/fixtures/acp.sh"),
                cwd: cwd.to_owned(),
                mode: RuntimeMode::Ask,
                model: None,
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                computer_use_enabled: false,
                provider_cursor: Some(ProviderResumeCursor::from_session_id(
                    ProviderKind::Cursor,
                    "saved".into(),
                )),
            },
            events,
        )
        .unwrap();
        let next = || rx.recv_timeout(Duration::from_secs(5)).expect("ACP event");
        // The provider rejects resume and replays on load. None of the old
        // chunks should reach the live session, including its private thought.
        match next() {
            DriverEvent::Connected {
                provider_cursor: Some(cursor),
            } => assert_eq!(cursor.native_id(), "saved"),
            event => panic!("expected connection, got {event:?}"),
        }
        for cancel in [false, true] {
            driver.prompt("review".into());
            assert!(matches!(next(), DriverEvent::TurnStarted));
            assert!(matches!(next(), DriverEvent::ReasoningDelta(text) if text == "thinking"));
            let DriverEvent::Permission {
                request_id,
                options,
                ..
            } = next()
            else {
                panic!("expected permission request");
            };
            assert_eq!(options.len(), 2);
            assert!(!options[0].allow);
            assert!(options[1].allow);
            if cancel {
                driver.cancel();
            } else {
                driver.respond(request_id, options[0].id.clone());
                let DriverEvent::UserInputRequested {
                    request_id,
                    questions,
                } = next()
                else {
                    panic!("expected Cursor question");
                };
                driver.respond_user_input(
                    request_id,
                    vec![UserInputAnswer {
                        question_id: questions[0].id.clone(),
                        answers: vec!["Stop".into()],
                    }],
                );
                assert!(matches!(next(), DriverEvent::TextDelta(text) if text == "denied"));
            }
            assert!(matches!(
                next(),
                DriverEvent::TurnFinished { success: true, .. }
            ));
        }
        drop(driver);
        assert!(matches!(next(), DriverEvent::ProcessExited));
    }

    /// Drives a real agent through the SDK-backed driver. Ignored by default:
    /// it needs the CLI installed, credentials, and the network.
    #[test]
    #[ignore = "requires an installed, authenticated grok"]
    fn grok_prompt_response_from_the_sdk_finishes_the_turn() {
        let binary = crate::command_env::find_executable("grok").expect("grok is not installed");
        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = AcpDriver::start(
            ProviderKind::Grok,
            DriverStartOptions {
                binary,
                cwd: std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")),
                mode: RuntimeMode::FullAccess,
                model: Some("grok-4.5".into()),
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                computer_use_enabled: false,
                provider_cursor: None,
            },
            events,
        )
        .expect("the ACP session should open");

        loop {
            let event = event_rx
                .recv_timeout(Duration::from_secs(60))
                .expect("the agent should report its session");
            match event {
                DriverEvent::Connected {
                    provider_cursor: Some(ProviderResumeCursor::Grok { .. }),
                } => break,
                DriverEvent::Error(error) => panic!("the agent reported: {error}"),
                _ => {}
            }
        }
        driver.prompt("hi".into());
        let mut finished = None;
        while let Ok(event) = event_rx.recv_timeout(Duration::from_secs(120)) {
            match event {
                DriverEvent::TurnFinished { success, .. } => {
                    finished = Some(success);
                    break;
                }
                DriverEvent::Error(error) => panic!("the agent reported: {error}"),
                _ => {}
            }
        }
        assert_eq!(finished, Some(true));
    }

    /// Covers Cursor's provider-private parameterized picker with a model id
    /// whose CLI alias carries both effort and fast-mode values.
    #[test]
    #[ignore = "requires an installed, authenticated cursor-agent"]
    fn cursor_parameterized_model_selection_finishes_a_real_turn() {
        let binary = crate::command_env::find_executable("cursor-agent")
            .expect("cursor-agent is not installed");
        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = AcpDriver::start(
            ProviderKind::Cursor,
            DriverStartOptions {
                binary,
                cwd: std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")),
                mode: RuntimeMode::FullAccess,
                model: Some("cursor-grok-4.6-xhigh".into()),
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                computer_use_enabled: false,
                provider_cursor: None,
            },
            events,
        )
        .expect("the ACP session should open");

        loop {
            let event = event_rx
                .recv_timeout(Duration::from_secs(60))
                .expect("the agent should report its session");
            match event {
                DriverEvent::Connected {
                    provider_cursor: Some(ProviderResumeCursor::Cursor { .. }),
                } => break,
                DriverEvent::Error(error) => panic!("the agent reported: {error}"),
                _ => {}
            }
        }
        driver.prompt("Reply exactly OK.".into());

        let mut produced_text = false;
        let mut finished = None;
        while let Ok(event) = event_rx.recv_timeout(Duration::from_secs(120)) {
            match event {
                DriverEvent::TextDelta(text) => produced_text |= !text.is_empty(),
                DriverEvent::TurnFinished { success, .. } => {
                    finished = Some(success);
                    break;
                }
                DriverEvent::Error(error) => panic!("the agent reported: {error}"),
                _ => {}
            }
        }
        assert!(produced_text, "the Cursor turn produced no text");
        assert_eq!(finished, Some(true));
    }

    /// The invariant Kimi's silent failures break: a turn may finish
    /// successfully or report why it did not, but it must never claim success
    /// having produced nothing at all. Holds whether or not the account is
    /// currently able to serve the request.
    #[test]
    #[ignore = "requires an installed, authenticated kimi"]
    fn kimi_never_reports_an_empty_turn_as_a_success() {
        let binary = crate::command_env::find_executable("kimi").expect("kimi is not installed");
        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = AcpDriver::start(
            ProviderKind::Kimi,
            DriverStartOptions {
                binary,
                cwd: std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")),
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
        .expect("the ACP session should open");

        loop {
            let event = event_rx
                .recv_timeout(Duration::from_secs(60))
                .expect("the agent should report its session");
            match event {
                DriverEvent::Connected {
                    provider_cursor: Some(ProviderResumeCursor::Kimi { .. }),
                } => break,
                DriverEvent::Error(error) => panic!("the agent reported: {error}"),
                _ => {}
            }
        }
        driver.prompt("Say hi in three words.".into());

        let mut produced_content = false;
        let mut reported_error = None;
        let mut finished = None;
        while let Ok(event) = event_rx.recv_timeout(Duration::from_secs(120)) {
            match event {
                DriverEvent::TextDelta(_) | DriverEvent::ReasoningDelta(_) => {
                    produced_content = true;
                }
                DriverEvent::Error(error) => reported_error = Some(error),
                DriverEvent::TurnFinished { success, .. } => {
                    finished = Some(success);
                    break;
                }
                _ => {}
            }
        }

        match finished.expect("the turn should settle") {
            true => assert!(
                produced_content,
                "the turn was reported successful without producing anything"
            ),
            false => assert!(
                reported_error.is_some_and(|error| !error.trim().is_empty()),
                "the turn failed without naming a reason"
            ),
        }
    }

    #[test]
    #[ignore = "requires an installed, authenticated agy binary"]
    fn antigravity_acp_driver_streams_tools_permissions_title_and_usage() {
        let binary = crate::command_env::find_executable("agy").expect("agy is not installed");
        let temp_dir = std::env::temp_dir().join(format!(
            "launcher-agy-acp-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let (events, event_rx) = crate::driver::test_event_channel();
        let driver = AcpDriver::start(
            ProviderKind::Antigravity,
            DriverStartOptions {
                binary: binary.clone(),
                cwd: temp_dir.clone(),
                mode: RuntimeMode::Ask,
                model: Some("gemini-3.8-flash".into()),
                reasoning_effort: Some("low".into()),
                service_tier: None,
                context_window: None,
                agent_preset: None,
                computer_use_enabled: false,
                provider_cursor: None,
            },
            events,
        )
        .expect("Antigravity ACP session should open");

        let session_id = loop {
            match event_rx
                .recv_timeout(Duration::from_secs(60))
                .expect("Antigravity should emit Connected")
            {
                DriverEvent::Connected {
                    provider_cursor: Some(ProviderResumeCursor::Antigravity { session_id, .. }),
                } => break session_id,
                DriverEvent::Error(error) => panic!("Antigravity reported error: {error}"),
                _ => {}
            }
        };

        driver.prompt(
            "Run `echo launcher-agy-ok` in shell and repeat the output in one short sentence."
                .into(),
        );

        let mut saw_permission = false;
        let mut saw_activity = false;
        let mut saw_title = false;
        let mut saw_usage = false;
        let mut text = String::new();
        let mut finished = None;
        while let Ok(event) = event_rx.recv_timeout(Duration::from_secs(90)) {
            match event {
                DriverEvent::Permission {
                    request_id,
                    options,
                    ..
                } => {
                    saw_permission = true;
                    let allow = options
                        .iter()
                        .find(|option| option.allow)
                        .expect("permission prompt should offer an allow option");
                    driver.respond(request_id, allow.id.clone());
                }
                DriverEvent::RichActivity(_) => saw_activity = true,
                DriverEvent::AutoTitleUpdated(Some(title)) if !title.trim().is_empty() => {
                    saw_title = true;
                }
                DriverEvent::UsageUpdated {
                    context_window: Some(window),
                    ..
                } if window > 0 => {
                    saw_usage = true;
                }
                DriverEvent::TextDelta(chunk) => text.push_str(&chunk),
                DriverEvent::Error(error) => panic!("Antigravity reported error: {error}"),
                DriverEvent::TurnFinished { success, .. } => {
                    finished = Some(success);
                    break;
                }
                _ => {}
            }
        }

        drop(driver);
        let _ = std::fs::remove_dir_all(&temp_dir);
        let mut clean = crate::command_env::command(&binary);
        let _ =
            crate::command_env::output(clean.args(["conversations", "clean", "-y", &session_id]));

        assert_eq!(finished, Some(true), "turn should succeed");
        assert!(
            saw_permission,
            "Ask mode should prompt for command permission"
        );
        assert!(saw_activity, "tool execution should emit RichActivity");
        assert!(saw_title, "Antigravity should push AutoTitleUpdated");
        assert!(saw_usage, "Antigravity should push UsageUpdated");
        assert!(
            text.contains("launcher-agy-ok"),
            "expected command output in reply, got: {text:?}"
        );
    }
}
