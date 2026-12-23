//! Codex app-server transport.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow};
use crossbeam_channel::{Sender, bounded, unbounded};
use parking_lot::Mutex;
use serde_json::{Value, json};
use uuid::Uuid;

mod requests;
mod subagents;

use super::computer_use as computer_use_runtime;
use super::subagent;
use crate::computer_use;
use crate::driver::{
    DriverControl, DriverEventSender, DriverEventSink, DriverStartOptions, SessionOptions,
};
use crate::model::{
    ActivityItem, ActivityKind, BackgroundWorkEvent, BackgroundWorkItem, BackgroundWorkKey,
    BackgroundWorkKind, BackgroundWorkStatus, DriverEvent, GoalOperation, PermissionOption,
    ProviderResumeCursor, RuntimeMode, ThreadGoal, ThreadGoalStatus, UserInputAnswer,
    UserInputOption, UserInputQuestion, unix_time_millis,
};

const DISABLE_EXTERNAL_COMPUTER_USE_PLUGIN: &str =
    "plugins.computer-use@openai-bundled.enabled=false";
// Codex 0.146 only resolves plugin enablement from user/profile config layers, so a
// process-local `-c` plugin override does not yet suppress its bundled capabilities.
const DISABLE_EXTERNAL_COMPUTER_USE_MCP_COMMAND: &str =
    "mcp_servers.computer-use.command=\"/usr/bin/true\"";
const DISABLE_EXTERNAL_COMPUTER_USE_MCP: &str = "mcp_servers.computer-use.enabled=false";
const DISABLE_EXTERNAL_COMPUTER_USE_SKILL: &str =
    r#"skills.config=[{name="computer-use:computer-use",enabled=false}]"#;
// Codex validates MCP transport fields even for disabled servers, so the
// override needs a valid stdio command before disabling the bundled server.
const DISABLE_CODEX_NODE_REPL_COMMAND: &str = "mcp_servers.node_repl.command=\"/usr/bin/true\"";
const DISABLE_CODEX_NODE_REPL: &str = "mcp_servers.node_repl.enabled=false";

enum CommandMessage {
    ServerReply(Value),
    Prompt(String),
    Steer(String),
    Cancel {
        expected_turn_id: Option<String>,
    },
    Respond {
        request_id: String,
        option_id: String,
    },
    RespondUserInput {
        request_id: String,
        answers: Vec<UserInputAnswer>,
    },
    PrepareFork {
        turns_to_remove: usize,
        response: Sender<Result<(String, String), String>>,
    },
    Options(SessionOptions),
    Goal(GoalOperation),
    RefreshBackgroundWork,
    StopBackgroundWork {
        key: BackgroundWorkKey,
        control_id: String,
    },
    GeneratedTitle(String),
    Rename(String),
    Shutdown,
}

struct PendingSteer {
    turn_id: String,
    client_id: String,
    message: String,
}

// An acknowledgement means the input was queued. Only the userMessage echo
// proves delivery. Never requeue uncertain input on interruption or disconnect.
fn finish_steers(
    pending: &Mutex<HashMap<u64, PendingSteer>>,
    turn: Option<&str>,
    events: &impl DriverEventSink,
) {
    let mut unresolved = pending
        .lock()
        .extract_if(|_, steer| turn.is_none_or(|id| id == steer.turn_id))
        .collect::<Vec<_>>();
    unresolved.sort_unstable_by_key(|(id, _)| *id);
    for (_, steer) in unresolved {
        let _ = events.send(DriverEvent::SteerUnconfirmed {
            message: steer.message,
            reason: tr!("codex.steer_unconfirmed"),
        });
    }
}

struct CodexTitleGeneration {
    enabled: bool,
    launched: bool,
}

#[derive(Default)]
struct BackgroundRpcState {
    // The writer must validate both ids, even for a stale remote client.
    child_turns: HashMap<String, String>,
    lists: HashSet<u64>,
    stops: HashMap<u64, (BackgroundWorkKey, String)>,
    unsupported: bool,
}

enum PendingBackgroundRpc {
    List,
    Stop(BackgroundWorkKey, String),
    Superseded,
}

/// Launcher-originated `thread/goal/*` requests awaiting their responses, plus
/// whether this Codex build answered the initial probe with "method not
/// found" — older app-servers have no goal API and should stay quiet.
#[derive(Default)]
struct GoalRpcState {
    pending: HashMap<u64, PendingGoalRpc>,
    unsupported: bool,
}

enum PendingGoalRpc {
    /// `thread/goal/get`. The automatic post-connect probe is `quiet`: its
    /// failure classifies support without surfacing an error.
    Get {
        quiet: bool,
    },
    Set,
    Clear,
    /// The clear half of a replace. Success chains the held set through the
    /// writer so the new objective starts with fresh accounting.
    ClearThenSet {
        objective: Option<String>,
        status: Option<ThreadGoalStatus>,
    },
}

impl BackgroundRpcState {
    fn stop(
        &mut self,
        request_id: u64,
        root: &str,
        key: BackgroundWorkKey,
        control_id: &str,
    ) -> Option<Value> {
        let request = match key.kind {
            BackgroundWorkKind::Subagent => {
                let child = &key.provider_id;
                if child == root || self.child_turns.get(child)?.as_str() != control_id {
                    return None;
                }
                json!({"method":"turn/interrupt","id":request_id,
                    "params":{"threadId":child, "turnId":control_id}})
            }
            BackgroundWorkKind::Process => json!({
                "method":"thread/backgroundTerminals/terminate","id":request_id,
                "params":{"threadId":root,"processId":control_id}
            }),
            BackgroundWorkKind::Monitor => return None,
        };
        self.stops.insert(request_id, (key, control_id.to_owned()));
        Some(request)
    }

    fn take(&mut self, id: u64) -> Option<PendingBackgroundRpc> {
        if self.lists.remove(&id) {
            Some(PendingBackgroundRpc::List)
        } else {
            let (key, control) = self.stops.remove(&id)?;
            if key.kind == BackgroundWorkKind::Subagent
                && self.child_turns.get(&key.provider_id) != Some(&control)
            {
                // Late failures belong to the old turn, just like late acks.
                return Some(PendingBackgroundRpc::Superseded);
            }
            Some(PendingBackgroundRpc::Stop(key, control))
        }
    }
}

pub struct CodexDriver {
    commands: Sender<CommandMessage>,
    binary: PathBuf,
    cwd: PathBuf,
    mode: RuntimeMode,
    computer_use_process_directory: Option<PathBuf>,
    computer_use_server_path: Option<PathBuf>,
    computer_use_preview_monitor: Option<computer_use_runtime::ComputerUsePreviewMonitor>,
}

struct CodexComputerUseConfig {
    server_path: PathBuf,
    server: String,
    repl: String,
    skill_root: PathBuf,
    process_directory: PathBuf,
    process_directory_config: String,
}

impl CodexComputerUseConfig {
    fn load() -> anyhow::Result<Self> {
        let server_path = computer_use::mcp_server_command()?;
        let server = toml_string(&server_path.display().to_string());
        let repl_path = computer_use::js_repl_server_path()?;
        let repl = toml_string(&repl_path.display().to_string());
        let skill_root = computer_use::skill_root_path()?;
        let process_directory = computer_use_runtime::create_process_directory()?;
        let process_directory_config = toml_string(&process_directory.display().to_string());
        Ok(Self {
            server_path,
            server,
            repl,
            skill_root,
            process_directory,
            process_directory_config,
        })
    }
}

/// Register Launcher's long-lived QuickJS MCP server and keep the raw native helper
/// private behind its built-in `cua` object. Codex sees only the compact
/// `js` / `js_reset` execution surface.
fn configure_computer_use_command(command: &mut Command, config: Option<&CodexComputerUseConfig>) {
    if let Some(config) = config {
        command
            .arg("-c")
            .arg(DISABLE_EXTERNAL_COMPUTER_USE_PLUGIN)
            .arg("-c")
            .arg(DISABLE_EXTERNAL_COMPUTER_USE_MCP_COMMAND)
            .arg("-c")
            .arg(DISABLE_EXTERNAL_COMPUTER_USE_MCP)
            .arg("-c")
            .arg(DISABLE_EXTERNAL_COMPUTER_USE_SKILL)
            .arg("-c")
            .arg(DISABLE_CODEX_NODE_REPL_COMMAND)
            .arg("-c")
            .arg(DISABLE_CODEX_NODE_REPL)
            .env("LAUNCHER_COMPUTER_USE_SERVER", &config.server_path)
            .env(
                "LAUNCHER_COMPUTER_USE_PROCESS_DIRECTORY",
                &config.process_directory,
            )
            .arg("-c")
            .arg(format!(
                "mcp_servers.launcher_js_repl.command={}",
                config.repl
            ))
            .arg("-c")
            .arg("mcp_servers.launcher_js_repl.args=[]")
            .arg("-c")
            .arg(format!(
                "mcp_servers.launcher_js_repl.env.LAUNCHER_COMPUTER_USE_SERVER={}",
                config.server
            ))
            .arg("-c")
            .arg(format!(
                "mcp_servers.launcher_js_repl.env.LAUNCHER_COMPUTER_USE_PROCESS_DIRECTORY={}",
                config.process_directory_config
            ));
    }
}

impl CodexDriver {
    pub fn start(options: DriverStartOptions, events: DriverEventSender) -> anyhow::Result<Self> {
        let DriverStartOptions {
            binary,
            cwd,
            mode,
            model,
            reasoning_effort,
            service_tier,
            context_window: _,
            agent_preset: _,
            computer_use_enabled,
            provider_cursor,
        } = options;
        let provider_session_id = match provider_cursor {
            Some(ProviderResumeCursor::Codex { thread_id }) => Some(thread_id),
            Some(cursor) => {
                return Err(anyhow!(
                    "cannot resume Codex from a {} cursor",
                    cursor.provider().display_name()
                ));
            }
            None => None,
        };
        let computer_use = computer_use_enabled
            .then(CodexComputerUseConfig::load)
            .transpose()?;
        let computer_use_skill_root = computer_use
            .as_ref()
            .map(|config| config.skill_root.clone());
        let computer_use_process_directory = computer_use
            .as_ref()
            .map(|config| config.process_directory.clone());
        let computer_use_server_path = computer_use
            .as_ref()
            .map(|config| config.server_path.clone());
        let title_binary = binary.clone();
        let title_cwd = cwd.clone();
        let mut command = crate::command_env::command(&binary);
        command.args(["app-server", "--stdio"]);
        configure_computer_use_command(&mut command, computer_use.as_ref());
        let command = command
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (output, exit) = super::output::Exit::channel()?;
        let mut child =
            crate::command_env::spawn(command).context("failed to start `codex app-server`")?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("Codex stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("Codex stdout unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("Codex stderr unavailable"))?;
        let stdout = output.watch(stdout);
        let stderr = output.watch(stderr);
        let computer_use_preview_monitor = computer_use_process_directory
            .as_ref()
            .map(|directory| {
                computer_use_runtime::ComputerUsePreviewMonitor::start(
                    directory.clone(),
                    events.clone(),
                )
            })
            .transpose()?;
        let (commands, command_rx) = unbounded();
        let thread_id = Arc::new(Mutex::new(None::<String>));
        let turn_id = Arc::new(Mutex::new(None::<String>));
        let turn_ids = Arc::new(Mutex::new(Vec::<String>::new()));
        let pending_steers = Arc::new(Mutex::new(HashMap::<u64, PendingSteer>::new()));
        let background_rpcs = Arc::new(Mutex::new(BackgroundRpcState::default()));
        let goal_rpcs = Arc::new(Mutex::new(GoalRpcState::default()));
        let pending_control = Arc::new(Mutex::new(PendingControlRpcs::default()));
        let title_generation = Arc::new(Mutex::new(CodexTitleGeneration {
            enabled: provider_session_id.is_none(),
            launched: false,
        }));

        let writer_thread_id = thread_id.clone();
        let writer_turn_id = turn_id.clone();
        let writer_turn_ids = turn_ids.clone();
        let writer_pending_steers = pending_steers.clone();
        let writer_background_rpcs = background_rpcs.clone();
        let writer_goal_rpcs = goal_rpcs.clone();
        let writer_pending_control = pending_control.clone();
        let writer_title_generation = title_generation.clone();
        let writer_events = events.clone();
        let cwd_string = cwd.display().to_string();
        thread::Builder::new()
            .name("launcher-codex-writer".into())
            .spawn(move || {
                let mut stdin = stdin;
                let initialize = json!({
                    "method": "initialize",
                    "id": 0,
                    "params": {
                        "clientInfo": {
                            "name": "launcher",
                            "title": "Launcher",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "capabilities": {
                            "experimentalApi": true
                        }
                    }
                });
                if write_json_line(&mut stdin, &initialize).is_err()
                    || write_json_line(
                        &mut stdin,
                        &json!({
                            "method": "initialized",
                            "params": {}
                        }),
                    )
                    .is_err()
                {
                    let _ = writer_events.send(DriverEvent::Error(tr!(
                        "errors.initialize_codex_app_server"
                    )));
                    return;
                }

                if let Some(computer_use_skill_root) = computer_use_skill_root {
                    // Register Launcher's bundled skill through Codex's discoverable-skill
                    // mechanism. Keep the skill out of developerInstructions so it is
                    // loaded and displayed like Codex's own bundled skills.
                    if write_json_line(
                        &mut stdin,
                        &json!({
                            "method": "skills/extraRoots/set",
                            "id": "launcher-computer-use-skill",
                            "params": {
                                "extraRoots": [computer_use_skill_root.display().to_string()]
                            }
                        }),
                    )
                    .is_err()
                    {
                        let _ = writer_events.send(DriverEvent::Error(tr!(
                            "errors.register_computer_use_skill"
                        )));
                        return;
                    }
                }

                // Every turn carries its own model, effort and tier, so changing
                // one of those is a new value here rather than a new process.
                // The permission policy is deliberately not in that set — see
                // `apply_options`.
                let (approval_policy, sandbox, approvals_reviewer) = codex_permissions(mode);
                let mut model = model;
                let mut reasoning_effort = reasoning_effort;
                let mut service_tier = service_tier;
                let open_thread = if let Some(thread_id) = provider_session_id {
                    let mut params = json!({
                        "threadId": thread_id,
                        "cwd": cwd_string,
                        "approvalPolicy": approval_policy,
                        "sandbox": sandbox,
                        "approvalsReviewer": approvals_reviewer
                    });
                    if let Some(model) = model.as_deref() {
                        params["model"] = json!(model);
                    }
                    if let Some(service_tier) = service_tier.as_deref() {
                        params["serviceTier"] = json!(service_tier);
                    }
                    json!({
                        "method": "thread/resume",
                        "id": 1,
                        "params": params
                    })
                } else {
                    let mut params = json!({
                        "cwd": cwd_string,
                        "approvalPolicy": approval_policy,
                        "sandbox": sandbox,
                        "approvalsReviewer": approvals_reviewer,
                        "serviceName": "launcher"
                    });
                    if let Some(model) = model.as_deref() {
                        params["model"] = json!(model);
                    }
                    if let Some(service_tier) = service_tier.as_deref() {
                        params["serviceTier"] = json!(service_tier);
                    }
                    json!({
                        "method": "thread/start",
                        "id": 1,
                        "params": params
                    })
                };
                let _ = write_json_line(&mut stdin, &open_thread);

                let mut next_request_id = 10_u64;
                while let Ok(command) = command_rx.recv() {
                    let message = match command {
                        CommandMessage::Prompt(text) => {
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                let _ = writer_events.send(DriverEvent::Error(tr!(
                                    "errors.codex_thread_open_incomplete"
                                )));
                                let _ = writer_events.send(DriverEvent::TurnFinished {
                                    success: false,
                                    summary: Some(tr!("errors.codex_thread_open_incomplete")),
                                });
                                continue;
                            };
                            next_request_id += 1;
                            let request_id = next_request_id;
                            let trimmed = text.trim();
                            let review = parse_codex_review_command(trimmed);
                            let compact = trimmed == "/compact";
                            let title_prompt = if compact || review.is_some() {
                                None
                            } else {
                                let title = writer_title_generation.lock();
                                (title.enabled && !title.launched)
                                    .then(|| title_prompt(&text).to_owned())
                            };
                            writer_pending_control.lock().opening = Some(OpeningTurn {
                                request_id,
                                compact,
                                title_prompt,
                                cancel_requested: false,
                            });
                            if compact {
                                writer_pending_control
                                    .lock()
                                    .turns
                                    .insert(request_id, (PendingTurnKind::Compact, Instant::now()));
                                emit_codex_rpc_diagnostic(
                                    "driver.rpc_dispatched",
                                    "compact",
                                    None,
                                    None,
                                );
                                json!({
                                    "method": "thread/compact/start",
                                    "id": request_id,
                                    "params": { "threadId": thread_id }
                                })
                            } else if let Some(review_target) = review {
                                writer_pending_control
                                    .lock()
                                    .turns
                                    .insert(request_id, (PendingTurnKind::Review, Instant::now()));
                                emit_codex_rpc_diagnostic(
                                    "driver.rpc_dispatched",
                                    "review",
                                    None,
                                    None,
                                );
                                json!({
                                    "method": "review/start",
                                    "id": request_id,
                                    "params": {
                                        "threadId": thread_id,
                                        "delivery": "inline",
                                        "target": review_target,
                                    }
                                })
                            } else {
                                writer_pending_control
                                    .lock()
                                    .turns
                                    .insert(request_id, (PendingTurnKind::Prompt, Instant::now()));
                                let mut params = turn_start_params(
                                    &thread_id,
                                    text,
                                    approval_policy,
                                    approvals_reviewer,
                                    sandbox,
                                );
                                if let Some(model) = model.as_deref() {
                                    params["model"] = json!(model);
                                }
                                if let Some(reasoning_effort) = reasoning_effort.as_deref() {
                                    params["effort"] = json!(reasoning_effort);
                                }
                                if let Some(service_tier) = service_tier.as_deref() {
                                    params["serviceTier"] = json!(service_tier);
                                }
                                json!({
                                    "method": "turn/start",
                                    "id": request_id,
                                    "params": params
                                })
                            }
                        }
                        CommandMessage::Steer(text) => {
                            let thread_id = writer_thread_id.lock().clone();
                            // Register under the turn lock so completion cannot
                            // drain the map just before the steer is inserted.
                            let active_turn = writer_turn_id.lock();
                            let (Some(thread_id), Some(expected_turn_id)) =
                                (thread_id, active_turn.clone())
                            else {
                                drop(active_turn);
                                let _ = writer_events.send(DriverEvent::SteerRejected {
                                    message: text,
                                    reason: tr!(
                                        "errors.provider_no_active_turn",
                                        provider = "Codex"
                                    ),
                                });
                                continue;
                            };
                            next_request_id += 1;
                            let request_id = next_request_id;
                            let client_id = Uuid::new_v4().to_string();
                            writer_pending_steers.lock().insert(
                                request_id,
                                PendingSteer {
                                    turn_id: expected_turn_id.clone(),
                                    client_id: client_id.clone(),
                                    message: text.clone(),
                                },
                            );
                            drop(active_turn);
                            let message = json!({
                                "method": "turn/steer",
                                "id": request_id,
                                "params": {
                                    "threadId": thread_id,
                                    "expectedTurnId": expected_turn_id,
                                    "clientUserMessageId": client_id,
                                    "input": [{"type": "text", "text": text}]
                                }
                            });
                            if let Err(error) = write_json_line(&mut stdin, &message) {
                                let Some(steer) = writer_pending_steers.lock().remove(&request_id)
                                else {
                                    continue;
                                };
                                let _ = writer_events.send(DriverEvent::SteerUnconfirmed {
                                    message: steer.message,
                                    reason: tr!(
                                        "errors.provider_transport_write",
                                        provider = "Codex",
                                        error = error
                                    ),
                                });
                            }
                            continue;
                        }
                        CommandMessage::Cancel { expected_turn_id } => {
                            if expected_turn_id.is_none()
                                && let Some(opening) = &mut writer_pending_control.lock().opening
                            {
                                opening.cancel_requested = true;
                                continue;
                            }
                            let (Some(thread_id), Some(turn_id)) = (
                                writer_thread_id.lock().clone(),
                                writer_turn_id.lock().clone(),
                            ) else {
                                continue;
                            };
                            if expected_turn_id.as_ref().is_some_and(|id| *id != turn_id) {
                                continue;
                            }
                            next_request_id += 1;
                            json!({
                                "method": "turn/interrupt",
                                "id": next_request_id,
                                "params": {"threadId": thread_id, "turnId": turn_id}
                            })
                        }
                        CommandMessage::ServerReply(reply) => reply,
                        CommandMessage::Respond {
                            request_id,
                            option_id,
                        } => {
                            let Some(reply) = writer_pending_control
                                .lock()
                                .requests
                                .respond(&request_id, &option_id)
                            else {
                                continue;
                            };
                            reply
                        }
                        CommandMessage::RespondUserInput {
                            request_id,
                            answers,
                        } => {
                            let Some(reply) = writer_pending_control
                                .lock()
                                .requests
                                .answer(&request_id, answers)
                            else {
                                continue;
                            };
                            reply
                        }
                        CommandMessage::PrepareFork {
                            turns_to_remove,
                            response,
                        } => {
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                let _ = response
                                    .send(Err("Codex did not finish opening its thread.".into()));
                                continue;
                            };
                            let last_turn_id = {
                                let turn_ids = writer_turn_ids.lock();
                                match fork_last_turn_id(&turn_ids, turns_to_remove) {
                                    Ok(turn_id) => turn_id,
                                    Err(error) => {
                                        let _ = response.send(Err(error));
                                        continue;
                                    }
                                }
                            };
                            let _ = response.send(Ok((thread_id, last_turn_id)));
                            continue;
                        }
                        CommandMessage::Options(options) => {
                            model = options.model;
                            reasoning_effort = options.reasoning_effort;
                            service_tier = options.service_tier;
                            continue;
                        }
                        CommandMessage::Goal(operation) => {
                            let quiet = matches!(operation, GoalOperation::Refresh);
                            if writer_goal_rpcs.lock().unsupported {
                                if !quiet {
                                    let _ = writer_events.send(DriverEvent::Error(tr!(
                                        "errors.codex_goals_unsupported"
                                    )));
                                }
                                continue;
                            }
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                if !quiet {
                                    let _ = writer_events.send(DriverEvent::Error(tr!(
                                        "errors.codex_thread_open_incomplete"
                                    )));
                                }
                                continue;
                            };
                            next_request_id += 1;
                            let request_id = next_request_id;
                            let (pending, message) = match operation {
                                GoalOperation::Refresh => (
                                    PendingGoalRpc::Get { quiet: true },
                                    json!({
                                        "method": "thread/goal/get",
                                        "id": request_id,
                                        "params": {"threadId": thread_id}
                                    }),
                                ),
                                GoalOperation::Clear => (
                                    PendingGoalRpc::Clear,
                                    json!({
                                        "method": "thread/goal/clear",
                                        "id": request_id,
                                        "params": {"threadId": thread_id}
                                    }),
                                ),
                                GoalOperation::Set {
                                    objective,
                                    status,
                                    replace: true,
                                } => (
                                    PendingGoalRpc::ClearThenSet { objective, status },
                                    json!({
                                        "method": "thread/goal/clear",
                                        "id": request_id,
                                        "params": {"threadId": thread_id}
                                    }),
                                ),
                                GoalOperation::Set {
                                    objective,
                                    status,
                                    replace: false,
                                } => (
                                    PendingGoalRpc::Set,
                                    json!({
                                        "method": "thread/goal/set",
                                        "id": request_id,
                                        "params": goal_set_params(&thread_id, objective, status)
                                    }),
                                ),
                            };
                            writer_goal_rpcs.lock().pending.insert(request_id, pending);
                            message
                        }
                        CommandMessage::RefreshBackgroundWork => {
                            {
                                let pending = writer_background_rpcs.lock();
                                if pending.unsupported || !pending.lists.is_empty() {
                                    continue;
                                }
                            }
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                continue;
                            };
                            next_request_id += 1;
                            writer_background_rpcs.lock().lists.insert(next_request_id);
                            json!({
                                "method": "thread/backgroundTerminals/list",
                                "id": next_request_id,
                                "params": {
                                    "threadId": thread_id,
                                    "cursor": null,
                                    "limit": 100
                                }
                            })
                        }
                        CommandMessage::StopBackgroundWork { key, control_id } => {
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                let _ = writer_events.send(DriverEvent::BackgroundWork(
                                    BackgroundWorkEvent::StopFailed {
                                        key,
                                        control_id: Some(control_id),
                                        message: tr!("errors.codex_thread_open_incomplete"),
                                    },
                                ));
                                continue;
                            };
                            next_request_id += 1;
                            let request = writer_background_rpcs.lock().stop(
                                next_request_id,
                                &thread_id,
                                key.clone(),
                                &control_id,
                            );
                            let Some(request) = request else {
                                subagent::stop_failed(
                                    &writer_events,
                                    key,
                                    control_id,
                                    tr!("background.stop_not_running"),
                                );
                                continue;
                            };
                            request
                        }
                        CommandMessage::GeneratedTitle(title) => {
                            // A delayed job must not overwrite a user's rename.
                            if !writer_title_generation.lock().enabled {
                                continue;
                            }
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                emit_codex_rpc_diagnostic(
                                    "driver.rpc_failed",
                                    "rename",
                                    None,
                                    Some("timeout waiting for thread id"),
                                );
                                continue;
                            };
                            // Update Launcher even if persisting the name back to
                            // Codex fails; the app-server notification will
                            // echo the same value when the write succeeds.
                            let _ = writer_events
                                .send(DriverEvent::AutoTitleUpdated(Some(title.clone())));
                            next_request_id += 1;
                            writer_pending_control
                                .lock()
                                .renames
                                .insert(next_request_id, Instant::now());
                            json!({
                                "method": "thread/name/set",
                                "id": next_request_id,
                                "params": {"threadId": thread_id, "name": title}
                            })
                        }
                        CommandMessage::Rename(title) => {
                            writer_title_generation.lock().enabled = false;
                            let Some(thread_id) = wait_for_thread_id(&writer_thread_id) else {
                                emit_codex_rpc_diagnostic(
                                    "driver.rpc_failed",
                                    "rename",
                                    None,
                                    Some("timeout waiting for thread id"),
                                );
                                continue;
                            };
                            next_request_id += 1;
                            writer_pending_control
                                .lock()
                                .renames
                                .insert(next_request_id, Instant::now());
                            emit_codex_rpc_diagnostic(
                                "driver.rpc_dispatched",
                                "rename",
                                None,
                                None,
                            );
                            json!({
                                "method": "thread/name/set",
                                "id": next_request_id,
                                "params": {
                                    "threadId": thread_id,
                                    "name": title,
                                }
                            })
                        }
                        CommandMessage::Shutdown => break,
                    };
                    if let Err(error) = write_json_line(&mut stdin, &message) {
                        if message.get("method").is_some()
                            && let Some(id) = message.get("id").and_then(Value::as_u64)
                        {
                            let mut control = writer_pending_control.lock();
                            if let Some((kind, started)) = control.turns.remove(&id) {
                                control.opening.take_if(|opening| opening.request_id == id);
                                drop(control);
                                emit_codex_rpc_diagnostic(
                                    "driver.rpc_failed",
                                    kind.operation_name(),
                                    Some(started.elapsed()),
                                    Some("transport write failed"),
                                );
                                let _ = writer_events.send(DriverEvent::TurnFinished {
                                    success: false,
                                    summary: Some(tr!(
                                        "errors.provider_transport_write",
                                        provider = "Codex",
                                        error = error
                                    )),
                                });
                            } else if let Some(started) = control.renames.remove(&id) {
                                emit_codex_rpc_diagnostic(
                                    "driver.rpc_failed",
                                    "rename",
                                    Some(started.elapsed()),
                                    Some("transport write failed"),
                                );
                            }
                        }
                        let _ = writer_events.send(DriverEvent::Error(tr!(
                            "errors.provider_transport_write",
                            provider = "Codex",
                            error = error
                        )));
                        break;
                    }
                }
            })?;

        let reader_thread_id = thread_id.clone();
        let reader_turn_id = turn_id.clone();
        let reader_turn_ids = turn_ids.clone();
        let reader_pending_steers = pending_steers.clone();
        let reader_background_rpcs = background_rpcs.clone();
        let reader_goal_rpcs = goal_rpcs.clone();
        let reader_pending_control = pending_control;
        let reader_title_generation = title_generation;
        let reader_commands = commands.clone();
        let reader_events = events.clone();
        let reader_thread = thread::Builder::new()
            .name("launcher-codex-reader".into())
            .spawn(move || {
                let mut stream_state = CodexStreamState {
                    pending_control: reader_pending_control,
                    ..CodexStreamState::default()
                };
                for line in BufReader::new(stdout).lines() {
                    match line {
                        Ok(line) if !line.trim().is_empty() => {
                            match serde_json::from_str::<Value>(&line) {
                                Ok(value) => {
                                    handle_codex_message(
                                        value,
                                        &reader_thread_id,
                                        &reader_turn_id,
                                        &reader_turn_ids,
                                        &reader_pending_steers,
                                        &reader_background_rpcs,
                                        &reader_goal_rpcs,
                                        &reader_commands,
                                        &reader_events,
                                        &mut stream_state,
                                    );
                                    if let Some(prompt) = stream_state.started_title_prompt.take() {
                                        {
                                            let mut title = reader_title_generation.lock();
                                            if !title.enabled || title.launched {
                                                continue;
                                            }
                                            title.launched = true;
                                        }
                                        let owner = Arc::downgrade(&reader_title_generation);
                                        let binary = title_binary.clone();
                                        let cwd = title_cwd.clone();
                                        let commands = reader_commands.clone();
                                        queue_title(move || {
                                            if owner
                                                .upgrade()
                                                .is_some_and(|state| state.lock().enabled)
                                                && let Ok(title) =
                                                    generate_codex_title(&binary, &cwd, &prompt)
                                            {
                                                let _ = commands
                                                    .send(CommandMessage::GeneratedTitle(title));
                                            }
                                        });
                                    }
                                }
                                Err(error) => {
                                    let _ = reader_events.send(DriverEvent::Error(tr!(
                                        "errors.provider_invalid_json",
                                        provider = "Codex",
                                        error = error
                                    )));
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(error) => {
                            let _ = reader_events.send(DriverEvent::Error(tr!(
                                "errors.provider_transport_read",
                                provider = "Codex",
                                error = error
                            )));
                            break;
                        }
                    }
                }
                // A killed child can leave a short message with no terminal
                // frame. Drain its last buffered text before ProcessExited.
                // Stop the writer registering steers after this final drain.
                reader_turn_id.lock().take();
                finish_steers(&reader_pending_steers, None, &reader_events);
                stream_state.subagents.flush(&reader_events);
            })?;

        let last_visible_stderr = Arc::new(Mutex::new(None::<String>));
        let stderr_last_error = last_visible_stderr.clone();
        let stderr_events = events.clone();
        let stderr_thread = thread::Builder::new()
            .name("launcher-codex-stderr".into())
            .spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if is_visible_stderr_notice(&line) {
                        let error = clean_stderr(&line);
                        *stderr_last_error.lock() = Some(error.clone());
                        let _ = stderr_events.send(DriverEvent::Error(error));
                    }
                }
            })?;

        thread::Builder::new()
            .name("launcher-codex-process".into())
            .spawn(move || {
                let status = child.wait();
                drop(exit);
                let _ = reader_thread.join();
                let _ = stderr_thread.join();
                match status {
                    Ok(status) if !status.success() && last_visible_stderr.lock().is_none() => {
                        let _ = events.send(DriverEvent::Error(tr!(
                            "errors.provider_exited",
                            provider = "Codex app-server",
                            status = status
                        )));
                    }
                    Err(error) => {
                        let _ = events.send(DriverEvent::Error(tr!(
                            "errors.read_provider_exit_status",
                            provider = "Codex app-server",
                            error = error
                        )));
                    }
                    _ => {}
                }
                let _ = events.send(DriverEvent::ProcessExited);
            })?;

        Ok(Self {
            commands,
            binary,
            cwd,
            mode,
            computer_use_process_directory,
            computer_use_server_path,
            computer_use_preview_monitor,
        })
    }
}

fn codex_permissions(mode: RuntimeMode) -> (&'static str, &'static str, &'static str) {
    match mode {
        RuntimeMode::Ask => ("untrusted", "read-only", "user"),
        RuntimeMode::AutoAcceptEdits => ("on-request", "workspace-write", "user"),
        RuntimeMode::Auto => ("on-request", "workspace-write", "auto_review"),
        RuntimeMode::FullAccess => ("never", "danger-full-access", "user"),
    }
}

fn codex_sandbox_policy(sandbox: &str) -> Value {
    match sandbox {
        "read-only" => json!({"type": "readOnly"}),
        "danger-full-access" => json!({"type": "dangerFullAccess"}),
        _ => json!({"type": "workspaceWrite"}),
    }
}

fn turn_start_params(
    thread_id: &str,
    text: String,
    approval_policy: &str,
    approvals_reviewer: &str,
    sandbox: &str,
) -> Value {
    json!({
        "threadId": thread_id,
        "input": [{"type": "text", "text": text}],
        "approvalPolicy": approval_policy,
        "approvalsReviewer": approvals_reviewer,
        "sandboxPolicy": codex_sandbox_policy(sandbox),
        // Some current models default reasoning summaries to `none`. Launcher has
        // a native reasoning disclosure, so explicitly request readable text.
        "summary": "auto"
    })
}

fn toml_string(value: &str) -> String {
    serde_json::to_string(value).expect("a filesystem path is always valid JSON")
}

/// `thread/goal/set` params. Omitted fields keep their provider-side value,
/// so a status-only change must not resend the objective.
fn goal_set_params(
    thread_id: &str,
    objective: Option<String>,
    status: Option<ThreadGoalStatus>,
) -> Value {
    let mut params = json!({"threadId": thread_id});
    if let Some(objective) = objective {
        params["objective"] = json!(objective);
    }
    if let Some(status) = status
        && let Ok(status) = serde_json::to_value(status)
    {
        params["status"] = status;
    }
    params
}

/// Parse the app-server's `goal` object. [`ThreadGoal`] mirrors its camelCase
/// field names, and serde ignores the extras (`threadId`, timestamps).
fn parse_thread_goal(goal: &Value) -> Option<ThreadGoal> {
    serde_json::from_value(goal.clone()).ok()
}

fn handle_goal_response(
    pending: PendingGoalRpc,
    value: &Value,
    goal_rpcs: &Mutex<GoalRpcState>,
    commands: &Sender<CommandMessage>,
    events: &impl DriverEventSink,
) {
    if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
        match pending {
            PendingGoalRpc::Get { quiet } => {
                // The automatic probe classifies support; an older app-server
                // without the goal API should not toast on every connect.
                let lowered = error.to_ascii_lowercase();
                if lowered.contains("method not found") || lowered.contains("unsupported") {
                    goal_rpcs.lock().unsupported = true;
                }
                if !quiet {
                    let _ = events.send(DriverEvent::Error(error.to_owned()));
                }
            }
            PendingGoalRpc::Set | PendingGoalRpc::Clear | PendingGoalRpc::ClearThenSet { .. } => {
                let _ = events.send(DriverEvent::Error(error.to_owned()));
            }
        }
        return;
    }
    match pending {
        PendingGoalRpc::Get { .. } => {
            let goal = value.pointer("/result/goal").and_then(parse_thread_goal);
            let _ = events.send(DriverEvent::GoalUpdated(goal));
        }
        PendingGoalRpc::Set => {
            if let Some(goal) = value.pointer("/result/goal").and_then(parse_thread_goal) {
                let _ = events.send(DriverEvent::GoalUpdated(Some(goal)));
            }
        }
        PendingGoalRpc::Clear => {
            let _ = events.send(DriverEvent::GoalUpdated(None));
        }
        PendingGoalRpc::ClearThenSet { objective, status } => {
            let _ = events.send(DriverEvent::GoalUpdated(None));
            let _ = commands.send(CommandMessage::Goal(GoalOperation::Set {
                objective,
                status,
                replace: false,
            }));
        }
    }
}

impl DriverControl for CodexDriver {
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
        let _ = self.commands.send(CommandMessage::Cancel {
            expected_turn_id: None,
        });
    }

    fn cancel_computer_use(&self) {
        if let (Some(directory), Some(server_path)) = (
            self.computer_use_process_directory.as_deref(),
            self.computer_use_server_path.as_deref(),
        ) {
            computer_use_runtime::stop_registered_processes(directory, server_path);
        }
    }

    fn refresh_background_work(&self) {
        let _ = self.commands.send(CommandMessage::RefreshBackgroundWork);
    }

    fn stop_background_work(&self, key: BackgroundWorkKey, control_id: String) {
        let _ = self
            .commands
            .send(CommandMessage::StopBackgroundWork { key, control_id });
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

    fn goal(&self, operation: GoalOperation) {
        let _ = self.commands.send(CommandMessage::Goal(operation));
    }

    fn rename(&self, title: String) {
        let _ = self.commands.send(CommandMessage::Rename(title));
    }

    fn apply_options(&self, options: SessionOptions) -> bool {
        // Model, effort and tier ride on every `turn/start`, so the next turn
        // picks them up. The approval policy and sandbox are not treated the
        // same way even though they are also per-turn fields: loosening or
        // tightening what an already-running agent may touch deserves a fresh
        // thread, so a mode change asks to be restarted instead.
        if options.mode != self.mode {
            return false;
        }
        self.commands.send(CommandMessage::Options(options)).is_ok()
    }

    fn fork(&self, turns_to_remove: usize) -> anyhow::Result<ProviderResumeCursor> {
        let (response_tx, response_rx) = bounded(1);
        self.commands
            .send(CommandMessage::PrepareFork {
                turns_to_remove,
                response: response_tx,
            })
            .context("Codex driver stopped before forking")?;
        let (thread_id, last_turn_id) = response_rx
            .recv_timeout(Duration::from_secs(15))
            .context("timed out waiting for Codex conversation fork")?
            .map_err(anyhow::Error::msg)?;
        // Keep the source transport free while the caller's background task
        // creates and closes the fork in its own short-lived app-server.
        crate::codex_session::fork_session_at_turn(
            &self.binary,
            &self.cwd,
            &thread_id,
            &last_turn_id,
        )
    }
}

impl Drop for CodexDriver {
    fn drop(&mut self) {
        self.cancel_computer_use();
        drop(self.computer_use_preview_monitor.take());
        if let Some(directory) = self.computer_use_process_directory.as_deref() {
            let _ = fs::remove_dir_all(directory);
        }
        let _ = self.commands.send(CommandMessage::Shutdown);
    }
}

fn write_json_line(writer: &mut impl Write, value: &Value) -> std::io::Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

const CODEX_TITLE_INSTRUCTIONS: &str = "Generate a concise title for the user's coding task. Return only a plain title of at most six words. Do not use tools, quotes, markdown, labels, or ending punctuation.";
const CODEX_TITLE_MODEL: &str = "gpt-5.6-luna";
const CODEX_TITLE_TIMEOUT: Duration = Duration::from_secs(60);

const MAX_TITLE_PROMPT_BYTES: usize = 8192;
const TITLE_WORKERS: usize = 2;
const TITLE_BACKLOG: usize = 16;

fn title_prompt(text: &str) -> &str {
    &text[..text.floor_char_boundary(MAX_TITLE_PROMPT_BYTES)]
}

type TitleJob = Box<dyn FnOnce() + Send>;

fn title_workers() -> Sender<TitleJob> {
    let (tx, rx) = bounded::<TitleJob>(TITLE_BACKLOG);
    for _ in 0..TITLE_WORKERS {
        let jobs = rx.clone();
        let _ = thread::Builder::new()
            .name("launcher-codex-title".into())
            .spawn(move || {
                for job in jobs {
                    job();
                }
            });
    }
    tx
}

// Optional title generation must never stall the app-server reader or start
// an unbounded number of CLI processes during parallel session creation.
fn queue_title(job: impl FnOnce() + Send + 'static) {
    static QUEUE: std::sync::OnceLock<Sender<TitleJob>> = std::sync::OnceLock::new();
    if let Err(error) = QUEUE.get_or_init(title_workers).try_send(Box::new(job)) {
        let mut event = launcher_diagnostics::Event::new("provider.title_skipped");
        event.provider = Some("codex");
        event.cause = Some(if error.is_full() {
            "queue_full"
        } else {
            "disconnected"
        });
        event.warn();
    }
}

fn codex_title_thread_params(cwd: &Path) -> Value {
    json!({
        "cwd": cwd.display().to_string(),
        "approvalPolicy": "never",
        "approvalsReviewer": "user",
        "sandbox": "read-only",
        "model": CODEX_TITLE_MODEL,
        "serviceName": "launcher-title",
        "baseInstructions": CODEX_TITLE_INSTRUCTIONS,
        "developerInstructions": CODEX_TITLE_INSTRUCTIONS,
        "ephemeral": true
    })
}

fn codex_title_turn_params(thread_id: &str, user_message: &str) -> Value {
    json!({
        "threadId": thread_id,
        "input": [{"type": "text", "text": user_message}],
        "approvalPolicy": "never",
        "approvalsReviewer": "user",
        "sandboxPolicy": {"type": "readOnly"},
        "effort": "low",
        "summary": "none",
        "outputSchema": {
            "type": "object",
            "properties": {
                "title": {"type": "string", "minLength": 1, "maxLength": 80}
            },
            "required": ["title"],
            "additionalProperties": false
        }
    })
}

/// Codex app-server can persist a thread name but does not generate one. Match
/// Codex Desktop's client-owned behavior with an isolated ephemeral turn, then
/// hand the result back to the main writer for `thread/name/set`.
fn generate_codex_title(binary: &Path, cwd: &Path, prompt: &str) -> anyhow::Result<String> {
    let started = Instant::now();
    let mut tokens = None;
    let result = run_title_request(binary, cwd, prompt, &mut tokens);
    let mut metric = launcher_diagnostics::Event::new(if result.is_ok() {
        "provider.title_completed"
    } else {
        "provider.title_failed"
    });
    metric.provider = Some("codex");
    metric.elapsed_ms = Some(started.elapsed().as_millis() as u64);
    metric.count = tokens;
    if let Err(error) = &result {
        metric.classify_error_only(error.root_cause());
        metric.warn();
    } else {
        metric.emit();
    }
    result
}

fn run_title_request(
    binary: &Path,
    cwd: &Path,
    prompt: &str,
    tokens: &mut Option<usize>,
) -> anyhow::Result<String> {
    let mut command = crate::command_env::command(binary);
    let command = command
        .args(["app-server", "--stdio"])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (output, exit) = super::output::Exit::channel()?;
    let mut child =
        crate::command_env::spawn(command).context("failed to start Codex title generation")?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("Codex title generation stdin is unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("Codex title generation stdout is unavailable"))?;
    let stdout = output.watch(stdout);
    let (messages, message_rx) = bounded::<Value>(16);
    let reader = thread::Builder::new()
        .name("launcher-codex-title-reader".into())
        .spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str::<Value>(&line)
                    && messages.send(value).is_err()
                {
                    break;
                }
            }
        })?;

    let result = (|| -> anyhow::Result<String> {
        write_json_line(
            &mut stdin,
            &json!({
                "method": "initialize",
                "id": 0,
                "params": {
                    "clientInfo": {
                        "name": "launcher-title",
                        "title": "Launcher Title",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "capabilities": {"experimentalApi": true}
                }
            }),
        )?;
        write_json_line(&mut stdin, &json!({"method": "initialized", "params": {}}))?;

        write_json_line(
            &mut stdin,
            &json!({
                "method": "thread/start",
                "id": 1,
                "params": codex_title_thread_params(cwd)
            }),
        )?;

        let deadline = Instant::now() + CODEX_TITLE_TIMEOUT;
        let mut title_thread_id = None::<String>;
        let mut generated = None::<String>;
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| anyhow!("Codex title generation timed out"))?;
            let value = message_rx
                .recv_timeout(remaining)
                .context("Codex title generation stopped before completion")?;
            if value.get("method").is_none()
                && matches!(value["id"].as_u64(), Some(0..=2))
                && let Some(error) = value.pointer("/error/message").and_then(Value::as_str)
            {
                // A rejected turn/start never emits turn/completed. Release
                // the worker immediately instead of occupying it for a minute.
                return Err(anyhow!("Codex rejected the title request: {error}"));
            }
            if value.get("method").and_then(Value::as_str) == Some("thread/tokenUsage/updated")
                && value.pointer("/params/threadId").and_then(Value::as_str)
                    == title_thread_id.as_deref()
            {
                *tokens = value
                    .pointer("/params/tokenUsage/last/totalTokens")
                    .and_then(Value::as_u64)
                    .and_then(|n| n.try_into().ok());
            }

            if value.get("id").and_then(Value::as_u64) == Some(1) && value.get("method").is_none() {
                let thread_id = value
                    .pointer("/result/thread/id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("Codex returned no title thread ID"))?
                    .to_owned();
                title_thread_id = Some(thread_id.clone());
                write_json_line(
                    &mut stdin,
                    &json!({
                        "method": "turn/start",
                        "id": 2,
                        "params": codex_title_turn_params(&thread_id, prompt)
                    }),
                )?;
                continue;
            }

            if value.get("method").and_then(Value::as_str) == Some("item/completed")
                && value.pointer("/params/threadId").and_then(Value::as_str)
                    == title_thread_id.as_deref()
                && value.pointer("/params/item/type").and_then(Value::as_str)
                    == Some("agentMessage")
                && let Some(text) = value.pointer("/params/item/text").and_then(Value::as_str)
            {
                generated = Some(text.to_owned());
                continue;
            }

            if value.get("method").and_then(Value::as_str) == Some("turn/completed")
                && value.pointer("/params/threadId").and_then(Value::as_str)
                    == title_thread_id.as_deref()
            {
                let status = value
                    .pointer("/params/turn/status")
                    .and_then(Value::as_str)
                    .unwrap_or("failed");
                if status != "completed" {
                    let message = value
                        .pointer("/params/turn/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("the title turn did not complete");
                    return Err(anyhow!("Codex title generation failed: {message}"));
                }
                return generated
                    .as_deref()
                    .and_then(normalize_codex_title)
                    .ok_or_else(|| anyhow!("Codex returned an empty task title"));
            }
        }
    })();

    drop(message_rx);
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    drop(exit);
    let _ = reader.join();
    result
}

fn normalize_codex_title(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let decoded = serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| match value {
            Value::String(title) => Some(title),
            Value::Object(object) => object
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_owned),
            _ => None,
        });
    let candidate = decoded.as_deref().unwrap_or(raw);
    let line = candidate
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("```") && *line != "json")?;
    let line = line
        .strip_prefix("Title:")
        .or_else(|| line.strip_prefix("title:"))
        .unwrap_or(line)
        .trim();
    let title = line
        .trim_matches(|character| matches!(character, '"' | '\'' | '`' | '#' | '*' | '_'))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let title = title.trim_end_matches(['.', ',', ':', ';']).trim();
    if title.is_empty() {
        return None;
    }
    let title = title.chars().take(80).collect::<String>();
    let title = title.trim_end().to_owned();
    (!title.is_empty()).then_some(title)
}

fn wait_for_thread_id(thread_id: &Mutex<Option<String>>) -> Option<String> {
    for _ in 0..500 {
        if let Some(thread_id) = thread_id.lock().clone() {
            return Some(thread_id);
        }
        thread::sleep(Duration::from_millis(20));
    }
    None
}

fn fork_last_turn_id(turn_ids: &[String], turns_to_remove: usize) -> Result<String, String> {
    turn_ids
        .len()
        .checked_sub(turns_to_remove)
        .and_then(|remaining| remaining.checked_sub(1))
        .and_then(|index| turn_ids.get(index))
        .cloned()
        .ok_or_else(|| "Codex has no completed turn at that response.".to_owned())
}

const CODEX_CITATION_START: char = '\u{e200}';
const CODEX_CITATION_END: char = '\u{e201}';
const CODEX_CITATION_SEPARATOR: char = '\u{e202}';

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PendingTurnKind {
    Prompt,
    Compact,
    Review,
}

impl PendingTurnKind {
    fn operation_name(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Compact => "compact",
            Self::Review => "review",
        }
    }
}

// The writer may receive Cancel before the reader knows the provider's turn
// id. Keep it with this specific start until turn/started or an RPC failure.
// A successful RPC response can precede the notification.
struct OpeningTurn {
    request_id: u64,
    compact: bool,
    cancel_requested: bool,
    // Dropped with this opening on rejection or completion without a start.
    title_prompt: Option<String>,
}

#[derive(Default)]
struct PendingControlRpcs {
    requests: requests::Pending,
    turns: HashMap<u64, (PendingTurnKind, Instant)>,
    opening: Option<OpeningTurn>,
    renames: HashMap<u64, Instant>,
}

fn emit_codex_rpc_diagnostic(
    name: &'static str,
    operation: &'static str,
    elapsed: Option<Duration>,
    error_hint: Option<&str>,
) {
    let mut event = launcher_diagnostics::Event::new(name);
    event.provider = Some("codex");
    event.operation = Some(operation);
    event.elapsed_ms = elapsed.map(|d| d.as_millis() as u64);
    if let Some(hint) = error_hint {
        event.describe(hint);
        event.error();
    } else {
        event.emit();
    }
}

#[derive(Default)]
struct MessageStream {
    id: Option<String>,
    raw: String,
    completed: HashSet<String>,
}

impl MessageStream {
    // Only a real change of item can release the previous item's queued
    // tools. Replays and the first id for an anonymous prefix keep its row.
    fn switches_item(&self, next: Option<&str>) -> bool {
        self.id
            .as_deref()
            .zip(next)
            .is_some_and(|(current, next)| current != next && !self.completed.contains(next))
    }

    fn select(&mut self, id: Option<&str>) -> bool {
        if let Some(id) = id {
            if self.completed.contains(id) {
                return false;
            }
            if self.id.as_deref() != Some(id) {
                // Legacy deltas can omit itemId. Bind that prefix to the
                // first identified snapshot instead of emitting it again.
                if self.id.replace(id.to_owned()).is_some() {
                    self.raw.clear();
                }
            }
        }
        true
    }

    fn delta(&mut self, id: Option<&str>, delta: &str) -> bool {
        if !self.select(id) {
            return false;
        }
        self.raw.push_str(delta);
        true
    }

    // The started frame may already contain text. Reconcile the raw prefix
    // before expanding citations so a final snapshot never repeats deltas.
    fn snapshot<'a>(&mut self, item: &'a Value, complete: bool) -> Option<&'a str> {
        let id = non_empty_string(item.get("id"));
        if !self.select(id) {
            return None;
        }
        let text = item.get("text").and_then(Value::as_str).unwrap_or_default();
        let suffix = text.strip_prefix(&self.raw).unwrap_or_default();
        if complete {
            if let Some(id) = self.id.take() {
                self.completed.insert(id);
            }
            self.raw.clear();
        } else {
            self.raw.push_str(suffix);
        }
        Some(suffix)
    }
}

#[derive(Default)]
struct Citations {
    citations: HashMap<String, String>,
    citation_numbers: HashMap<String, usize>,
    citation_buffer: String,
    next_citation_number: usize,
}

#[derive(Default)]
struct CodexStreamState {
    started_title_prompt: Option<String>,
    citations: Citations,
    message: MessageStream,
    // An activity started while an identified message is still open
    // belongs after its row, even if more deltas arrive after that tool.
    pending_activities: Vec<ActivityItem>,
    subagents: subagents::Subagents,
    /// Item id and part index of the reasoning chunk currently streaming.
    reasoning_part: Option<(String, u64)>,
    emitted_text: bool,
    saw_compaction_item: bool,
    compaction_completed: bool,
    compaction_error: Option<String>,
    active_turn_is_compact: bool,
    turn_finished: bool,
    last_turn_error: Option<String>,
    retries: usize,
    pending_control: Arc<Mutex<PendingControlRpcs>>,
}

impl CodexStreamState {
    fn finish_requests(
        &self,
        thread_id: &Mutex<Option<String>>,
        turn: Option<&str>,
        commands: &Sender<CommandMessage>,
    ) {
        let pending = std::mem::take(&mut self.pending_control.lock().requests);
        let thread = thread_id.lock().clone();
        pending.finish_root(thread.as_deref(), turn, commands);
    }

    fn begin_turn(&mut self) {
        self.citations = Citations::default();
        self.message = MessageStream::default();
        self.reasoning_part = None;
        self.emitted_text = false;
        self.saw_compaction_item = false;
        self.compaction_completed = false;
        self.compaction_error = None;
        self.turn_finished = false;
        self.last_turn_error = None;
        self.retries = 0;
    }

    fn emit_text(&mut self, text: &str, events: &impl DriverEventSink) {
        if text.is_empty() {
            return;
        }
        let delta = self.citations.rewrite_citation_delta(text);
        if !delta.is_empty() {
            self.emitted_text = true;
            let _ = events.send(DriverEvent::TextDelta(delta));
        }
    }

    fn flush_activities(&mut self, events: &impl DriverEventSink) {
        for item in self.pending_activities.drain(..) {
            let _ = events.send(DriverEvent::RichActivity(item));
        }
    }
}

impl Citations {
    fn capture_citations(&mut self, item: &Value) {
        if item.get("type").and_then(Value::as_str) != Some("webSearch") {
            return;
        }
        let Some(results) = item.get("results").and_then(Value::as_array) else {
            return;
        };
        for result in results {
            let reference = result
                .get("ref_id")
                .or_else(|| result.get("refId"))
                .and_then(Value::as_str)
                .filter(|reference| !reference.is_empty());
            let url = result
                .get("url")
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty());
            if let (Some(reference), Some(url)) = (reference, url) {
                self.citations.insert(reference.into(), url.into());
            }
        }
    }

    fn rewrite_citation_delta(&mut self, delta: &str) -> String {
        self.citation_buffer.push_str(delta);
        let mut input = std::mem::take(&mut self.citation_buffer);
        let mut output = String::with_capacity(input.len());

        loop {
            let Some(start) = input.find(CODEX_CITATION_START) else {
                output.push_str(&input);
                break;
            };
            output.push_str(&input[..start]);
            let marker_start = start + CODEX_CITATION_START.len_utf8();
            let Some(end_offset) = input[marker_start..].find(CODEX_CITATION_END) else {
                self.citation_buffer.push_str(&input[start..]);
                break;
            };
            let marker_end = marker_start + end_offset;
            let marker = &input[marker_start..marker_end];
            let citation = self.render_citation(marker);
            if !citation.is_empty() {
                if output
                    .chars()
                    .last()
                    .is_some_and(|character| !character.is_whitespace())
                {
                    output.push(' ');
                }
                output.push_str(&citation);
            }
            input.drain(..marker_end + CODEX_CITATION_END.len_utf8());
        }

        output
    }

    fn render_citation(&mut self, marker: &str) -> String {
        let mut parts = marker.split(CODEX_CITATION_SEPARATOR);
        if parts.next() != Some("cite") {
            return String::new();
        }

        let mut links = Vec::new();
        for reference in parts.filter(|part| !part.is_empty()) {
            let Some(url) = self.citations.get(reference).cloned() else {
                continue;
            };
            let number = *self
                .citation_numbers
                .entry(reference.into())
                .or_insert_with(|| {
                    self.next_citation_number += 1;
                    self.next_citation_number
                });
            links.push(format!("[{number}]({})", markdown_link_destination(&url)));
        }
        links.join(" ")
    }
}

fn markdown_link_destination(url: &str) -> String {
    url.replace('\\', "\\\\")
        .replace('(', "\\(")
        .replace(')', "\\)")
}

fn json_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn codex_background_terminal(item: &Value) -> Option<BackgroundWorkItem> {
    let item_id = json_id(item.get("itemId").or_else(|| item.get("id")))?;
    let process_id = json_id(item.get("processId"))?;
    let command = item
        .get("command")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| tr!("background.process"));
    let mut work = BackgroundWorkItem::new(
        BackgroundWorkKind::Process,
        item_id,
        command.clone(),
        BackgroundWorkStatus::Running,
    );
    work.command = Some(command);
    work.cwd = item.get("cwd").and_then(Value::as_str).map(str::to_owned);
    let mut telemetry = Vec::new();
    if let Some(pid) = item.get("osPid").and_then(Value::as_u64) {
        telemetry.push(format!("PID {pid}"));
    }
    if let Some(cpu) = item.get("cpuPercent").and_then(Value::as_f64) {
        telemetry.push(format!("CPU {cpu:.1}%"));
    }
    if let Some(rss_kb) = item.get("rssKb").and_then(Value::as_u64) {
        telemetry.push(format!("{:.1} MB", (rss_kb as f64 / 1024.0).max(0.1)));
    }
    if !telemetry.is_empty() {
        work.detail = Some(telemetry.join("  ·  "));
    }
    work.background = true;
    work.can_stop = true;
    work.control_id = Some(process_id);
    work.updated_at_ms = unix_time_millis();
    Some(work)
}

fn codex_command_work(item: &Value, complete: bool) -> Option<BackgroundWorkItem> {
    if item.get("type").and_then(Value::as_str) != Some("commandExecution") {
        return None;
    }
    let item_id = item.get("id").and_then(Value::as_str)?.to_owned();
    let command = item
        .get("command")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| tr!("background.command"));
    let exit_code = item
        .get("exitCode")
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok());
    let status = if !complete {
        BackgroundWorkStatus::Running
    } else if codex_item_failed(item) || exit_code.is_some_and(|code| code != 0) {
        BackgroundWorkStatus::Failed
    } else {
        BackgroundWorkStatus::Completed
    };
    let mut work = BackgroundWorkItem::new(
        BackgroundWorkKind::Process,
        item_id.clone(),
        command.clone(),
        status,
    );
    work.command = Some(command);
    work.cwd = item.get("cwd").and_then(Value::as_str).map(str::to_owned);
    // This is also the foreground registry, needed for live output deltas
    // and promotion to a background terminal. Only the native terminal list
    // sets background=true. Never broadcast another full completed result.
    if let Some(output) = item
        .get("aggregatedOutput")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let start = output.ceil_char_boundary(output.len().saturating_sub(64 * 1024));
        work.output_truncated = start != 0;
        work.output = Some(output[start..].to_owned());
    }
    work.duration_ms = item
        .get("durationMs")
        .or_else(|| item.get("duration_ms"))
        .and_then(Value::as_u64);
    work.exit_code = exit_code;
    work.control_id = json_id(item.get("processId"));
    work.origin_activity_id = Some(item_id);
    work.updated_at_ms = unix_time_millis();
    Some(work)
}

fn codex_agent_status(status: &str) -> BackgroundWorkStatus {
    match status {
        "pendingInit" => BackgroundWorkStatus::Starting,
        "running" => BackgroundWorkStatus::Running,
        "completed" | "shutdown" => BackgroundWorkStatus::Completed,
        "interrupted" => BackgroundWorkStatus::Stopped,
        "errored" | "notFound" => BackgroundWorkStatus::Failed,
        _ => BackgroundWorkStatus::Running,
    }
}

fn codex_subagent_work(item: &Value) -> Vec<BackgroundWorkItem> {
    let origin = non_empty_string(item.get("id"));
    let model = non_empty_string(item.get("model"));
    if item["type"] == "subAgentActivity" {
        let Some(id) = non_empty_string(item.get("agentThreadId")) else {
            return vec![];
        };
        let path = non_empty_string(item.get("agentPath"));
        let status = match item["kind"].as_str() {
            Some("completed") => BackgroundWorkStatus::Completed,
            Some("interrupted") => BackgroundWorkStatus::Stopped,
            Some("started" | "interacted") => BackgroundWorkStatus::Starting,
            _ => return vec![],
        };
        let mut work = subagent::new(id, path, origin, status);
        work.background = true;
        work.model = model.map(str::to_owned);
        return vec![work];
    }
    if item["type"] != "collabAgentToolCall" {
        return vec![];
    }
    let states = item.get("agentsStates").and_then(Value::as_object);
    let receivers = item
        .get("receiverThreadIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    let mut seen = HashSet::new();
    receivers
        .chain(
            states
                .into_iter()
                .flat_map(|s| s.keys().map(String::as_str)),
        )
        .filter(|id| !id.is_empty() && seen.insert(*id))
        .filter_map(|id| {
            let state = states.and_then(|s| s.get(id));
            let status = state.and_then(|s| s["status"].as_str());
            if status == Some("notFound") || (status.is_none() && item["tool"] != "spawnAgent") {
                return None;
            }
            let prompt = non_empty_string(item.get("prompt"));
            let mut work = subagent::new(
                id,
                prompt,
                origin,
                codex_agent_status(status.unwrap_or("pendingInit")),
            );
            work.background = true;
            work.detail = state
                .and_then(|s| non_empty_string(s.get("message")))
                .map(|s| Citations::default().rewrite_citation_delta(s));
            work.command = prompt.map(str::to_owned);
            work.role = non_empty_string(item.get("agentType").or_else(|| item.get("role")))
                .map(split_camel_case);
            work.model = model.map(str::to_owned);
            work.parent_id = non_empty_string(item.get("senderThreadId")).map(str::to_owned);
            Some(work)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn handle_codex_message(
    value: Value,
    thread_id: &Mutex<Option<String>>,
    turn_id: &Mutex<Option<String>>,
    turn_ids: &Mutex<Vec<String>>,
    pending_steers: &Mutex<HashMap<u64, PendingSteer>>,
    background_rpcs: &Mutex<BackgroundRpcState>,
    goal_rpcs: &Mutex<GoalRpcState>,
    commands: &Sender<CommandMessage>,
    events: &impl DriverEventSink,
    stream_state: &mut CodexStreamState,
) {
    // JSON-RPC IDs are scoped to each peer, so an app-server request may use
    // the same numeric ID as one of Launcher's earlier requests. Only messages
    // without a method are responses to Launcher-originated requests.
    let is_response = value.get("method").is_none();
    let pending_goal = is_response
        .then(|| value.get("id").and_then(Value::as_u64))
        .flatten()
        .and_then(|id| goal_rpcs.lock().pending.remove(&id));
    if let Some(pending) = pending_goal {
        handle_goal_response(pending, &value, goal_rpcs, commands, events);
        return;
    }
    let pending_background = is_response
        .then(|| value.get("id").and_then(Value::as_u64))
        .flatten()
        .and_then(|id| background_rpcs.lock().take(id));
    if let Some(pending) = pending_background {
        match pending {
            PendingBackgroundRpc::List => {
                if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
                    if error.to_ascii_lowercase().contains("method not found")
                        || error.to_ascii_lowercase().contains("unsupported")
                    {
                        background_rpcs.lock().unsupported = true;
                    }
                } else {
                    let items = value
                        .pointer("/result/data")
                        .or_else(|| value.pointer("/result/items"))
                        .or_else(|| value.get("result"))
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(codex_background_terminal)
                        .collect();
                    let _ = events.send(DriverEvent::BackgroundWork(
                        BackgroundWorkEvent::ReconcileProcesses { items },
                    ));
                }
            }
            PendingBackgroundRpc::Superseded => {}
            PendingBackgroundRpc::Stop(key, control_id) => {
                if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
                    subagent::stop_failed(events, key, control_id, error.to_owned());
                } else if key.kind == BackgroundWorkKind::Subagent {
                    // The interrupt only acknowledges delivery. A child turn
                    // can already be running again by the time this arrives.
                } else if value.pointer("/result/terminated").and_then(Value::as_bool)
                    == Some(false)
                {
                    subagent::stop_failed(
                        events,
                        key,
                        control_id,
                        tr!("background.stop_not_running"),
                    );
                } else {
                    let mut item = BackgroundWorkItem::new(
                        key.kind,
                        key.provider_id.clone(),
                        "",
                        BackgroundWorkStatus::Stopped,
                    );
                    item.key = key;
                    item.background = true;
                    item.updated_at_ms = unix_time_millis();
                    let _ = events.send(DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(
                        item,
                    )));
                }
            }
        }
        return;
    }
    if is_response
        && let Some(id) = value.get("id").and_then(Value::as_u64)
        && id != 1
    {
        if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
            let rejected = pending_steers.lock().remove(&id);
            if let Some(steer) = rejected {
                let _ = events.send(DriverEvent::SteerRejected {
                    message: steer.message,
                    reason: error.to_owned(),
                });
                return;
            }
        } else if pending_steers.lock().contains_key(&id) {
            return;
        }
    }

    if is_response && value.get("id").and_then(Value::as_u64) == Some(1) {
        if let Some(id) = value.pointer("/result/thread/id").and_then(Value::as_str) {
            *turn_ids.lock() = value
                .pointer("/result/thread/turns")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|turn| turn.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect();
            *thread_id.lock() = Some(id.to_owned());
            if let Some(title) = value
                .pointer("/result/thread/name")
                .and_then(Value::as_str)
                .filter(|title| !title.trim().is_empty())
            {
                let _ = events.send(DriverEvent::AutoTitleUpdated(Some(title.to_owned())));
            }
            let _ = events.send(DriverEvent::Connected {
                provider_cursor: Some(ProviderResumeCursor::Codex {
                    thread_id: id.to_owned(),
                }),
            });
            // A resumed thread may carry a goal set in an earlier run; probe
            // once so the client shows it without waiting for a notification.
            let _ = commands.send(CommandMessage::Goal(GoalOperation::Refresh));
        } else if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
            let _ = events.send(DriverEvent::Error(error.to_owned()));
        }
        return;
    }

    let Some(method) = value.get("method").and_then(Value::as_str) else {
        if let Some(id) = value.get("id").and_then(Value::as_u64) {
            let pending_turn = stream_state.pending_control.lock().turns.remove(&id);
            if let Some((kind, started)) = pending_turn {
                if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
                    stream_state
                        .pending_control
                        .lock()
                        .opening
                        .take_if(|opening| opening.request_id == id);
                    stream_state.finish_requests(thread_id, None, commands);
                    emit_codex_rpc_diagnostic(
                        "driver.rpc_failed",
                        kind.operation_name(),
                        Some(started.elapsed()),
                        Some(error),
                    );
                    let _ = events.send(DriverEvent::Error(error.to_owned()));
                    let _ = events.send(DriverEvent::TurnFinished {
                        success: false,
                        summary: Some(error.to_owned()),
                    });
                } else if kind == PendingTurnKind::Compact {
                    stream_state.active_turn_is_compact = true;
                }
                return;
            }
            let pending_rename = stream_state.pending_control.lock().renames.remove(&id);
            if let Some(started) = pending_rename {
                if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
                    emit_codex_rpc_diagnostic(
                        "driver.rpc_failed",
                        "rename",
                        Some(started.elapsed()),
                        Some(error),
                    );
                    let _ = events.send(DriverEvent::Error(error.to_owned()));
                }
                return;
            }
        }
        if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
            let _ = events.send(DriverEvent::Error(error.to_owned()));
        }
        return;
    };
    let params = &value["params"];

    // Requests (approvals and questions) must still be answered via their
    // original JSON-RPC id even when the requesting turn is a child.
    if let Some(id) = value.get("id")
        && requests::handle(
            id,
            method,
            params,
            &stream_state.pending_control,
            commands,
            events,
        )
    {
        return;
    }
    if method == "serverRequest/resolved" {
        let resolved = stream_state.pending_control.lock().requests.resolve(params);
        if let Some(request_id) = resolved {
            let _ = events.send(DriverEvent::RequestResolved { request_id });
        }
        return;
    }
    if value.get("id").is_none() {
        if method == "thread/started" {
            if let Some(root) = thread_id.lock().clone() {
                stream_state
                    .subagents
                    .observe_thread(&root, &params["thread"], events);
            }
            return;
        }
        if let Some(thread) = non_empty_string(params.get("threadId")) {
            let other = thread_id
                .lock()
                .as_ref()
                .filter(|root| root.as_str() != thread)
                .cloned();
            if let Some(root) = other {
                // A fast child may start before the parent receives the
                // completed spawn. Only accept a matching root turn.
                if method == "turn/started"
                    && let Some(link) = non_empty_string(params.pointer("/turn/rootTurnId"))
                    && turn_id.lock().as_deref() == Some(link)
                {
                    stream_state.subagents.ensure_child(&root, thread);
                }
                if method == "turn/completed" {
                    let withdrawn = stream_state
                        .pending_control
                        .lock()
                        .requests
                        .finish_child(thread, non_empty_string(params.pointer("/turn/id")));
                    for request_id in withdrawn {
                        let _ = events.send(DriverEvent::RequestResolved { request_id });
                    }
                }
                stream_state.subagents.handle(
                    &root,
                    thread,
                    method,
                    params,
                    background_rpcs,
                    events,
                );
                return;
            }
        }
        if (matches!(
            method,
            "turn/completed" | "error" | "thread/tokenUsage/updated"
        ) || method.starts_with("item/"))
            && let Some(turn) = params
                .get("turnId")
                .or_else(|| params.pointer("/turn/id"))
                .and_then(Value::as_str)
            && turn_id
                .lock()
                .as_deref()
                .is_some_and(|active| active != turn)
        {
            return;
        }
    }

    match method {
        "turn/started" => {
            let started = non_empty_string(params.pointer("/turn/id"));
            // Ignore replays during a live turn. A new turn after idle can
            // reuse an id, and a resumed thread can already list that turn.
            if let Some(id) = started
                && turn_id.lock().is_some()
                && turn_ids.lock().iter().rev().any(|seen| seen == id)
            {
                return;
            }
            stream_state.flush_activities(events);
            stream_state.begin_turn();
            if let Some(id) = started {
                let previous = turn_id.lock().replace(id.to_owned());
                if let Some(previous) = previous.filter(|previous| previous != id) {
                    finish_steers(pending_steers, Some(&previous), events);
                }
                // Publish the id before clearing the opening state, so the
                // writer cannot miss both. Never retarget a deferred cancel.
                let opening = stream_state.pending_control.lock().opening.take();
                if let Some(opening) = opening {
                    if opening.cancel_requested {
                        let _ = commands.send(CommandMessage::Cancel {
                            expected_turn_id: Some(id.to_owned()),
                        });
                    } else if non_empty_string(params.get("threadId")).is_some() {
                        // Non-root turns were routed to subagents above.
                        stream_state.started_title_prompt = opening.title_prompt;
                    }
                }
                let mut turn_ids = turn_ids.lock();
                if turn_ids.last().is_none_or(|last| last != id) {
                    turn_ids.push(id.to_owned());
                }
            }
            let _ = events.send(DriverEvent::TurnStarted);
        }
        "item/agentMessage/delta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                let id = non_empty_string(params.get("itemId"));
                if stream_state.message.switches_item(id) {
                    stream_state.flush_activities(events);
                }
                if stream_state.message.delta(id, delta) {
                    stream_state.emit_text(delta, events);
                }
            }
        }
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            if let Some(delta) = params
                .get("delta")
                .and_then(Value::as_str)
                .filter(|delta| !delta.is_empty())
            {
                // Codex splits reasoning into parts and numbers them, but the deltas
                // carry no separator of their own. Concatenating them runs the parts
                // together, which also glues the bold headers into `****`.
                let part = params
                    .get("summaryIndex")
                    .or_else(|| params.get("contentIndex"))
                    .and_then(Value::as_u64)
                    .map(|index| {
                        (
                            params
                                .get("itemId")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            index,
                        )
                    });
                if let Some(part) = part {
                    let previous = stream_state.reasoning_part.replace(part.clone());
                    if previous.is_some_and(|previous| previous != part) {
                        let _ = events.send(DriverEvent::ReasoningDelta("\n\n".to_owned()));
                    }
                }
                let _ = events.send(DriverEvent::ReasoningDelta(delta.to_owned()));
            }
        }
        "item/commandExecution/outputDelta" => {
            if let (Some(item_id), Some(delta)) = (
                params.get("itemId").and_then(Value::as_str),
                params.get("delta").and_then(Value::as_str),
            ) && !delta.is_empty()
            {
                let _ = events.send(DriverEvent::BackgroundWork(
                    BackgroundWorkEvent::OutputDelta {
                        key: BackgroundWorkKey::new(BackgroundWorkKind::Process, item_id),
                        delta: delta.to_owned(),
                    },
                ));
            }
        }
        "item/started" | "item/completed" => {
            if let Some(item) = params.get("item") {
                stream_state.citations.capture_citations(item);
                let complete = method == "item/completed";
                if let Some(work) = codex_command_work(item, complete) {
                    let _ = events.send(DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(
                        work,
                    )));
                }
                let item_type = item.get("type").and_then(Value::as_str);
                if item_type == Some("userMessage") {
                    if let (Some(client_id), Some(turn)) = (
                        non_empty_string(item.get("clientId")),
                        non_empty_string(params.get("turnId")),
                    ) {
                        let accepted = {
                            let mut pending = pending_steers.lock();
                            let id = pending.iter().find_map(|(&id, s)| {
                                (s.turn_id == turn && s.client_id == client_id).then_some(id)
                            });
                            id.and_then(|id| pending.remove(&id))
                        };
                        if let Some(steer) = accepted {
                            let _ = events.send(DriverEvent::SteerAccepted {
                                message: steer.message,
                            });
                        }
                    }
                    return;
                }
                if item_type == Some("agentMessage") {
                    if stream_state
                        .message
                        .switches_item(non_empty_string(item.get("id")))
                    {
                        stream_state.flush_activities(events);
                    }
                    if let Some(suffix) = stream_state.message.snapshot(item, complete) {
                        stream_state.emit_text(suffix, events);
                        if complete {
                            stream_state.citations.citation_buffer.clear();
                            stream_state.flush_activities(events);
                        }
                    }
                    return;
                }
                if matches!(item_type, Some("collabAgentToolCall" | "subAgentActivity"))
                    && let Some(root) = thread_id.lock().clone()
                {
                    stream_state
                        .subagents
                        .observe_item(&root, &root, item, events);
                }
                if item_type == Some("contextCompaction") {
                    stream_state.saw_compaction_item = true;
                    if complete {
                        stream_state.compaction_completed = true;
                        if codex_item_failed(item) {
                            stream_state.compaction_error = item
                                .pointer("/error/message")
                                .or_else(|| item.get("error"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                                .or_else(|| Some(tr!("activity.compaction_failed")));
                        }
                    }
                }
                if complete
                    && item_type == Some("exitedReviewMode")
                    && !stream_state.emitted_text
                    && let Some(review_text) = item
                        .get("review")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                {
                    let rewritten = stream_state.citations.rewrite_citation_delta(review_text);
                    stream_state.citations.citation_buffer.clear();
                    if !rewritten.is_empty() {
                        stream_state.emitted_text = true;
                        let _ = events.send(DriverEvent::TextDelta(rewritten));
                    }
                }
                let kind = codex_activity_kind(item);
                if let Some(kind) = kind {
                    let title = if item_type == Some("contextCompaction") {
                        if complete {
                            tr!("activity.compacted_context")
                        } else {
                            tr!("activity.compacting_context")
                        }
                    } else {
                        codex_item_title(item)
                    };
                    let mut activity = ActivityItem::new(
                        item.get("id").and_then(Value::as_str).map(str::to_owned),
                        kind,
                        title,
                        None,
                        complete,
                    )
                    .with_tool_name(item.get("tool").and_then(Value::as_str))
                    .with_mcp_server(item.get("server").and_then(Value::as_str))
                    .with_arguments(codex_item_arguments(item))
                    .with_activity_source(Some(item))
                    .with_image_urls(codex_item_image_urls(item))
                    .with_failed(codex_item_failed(item));
                    // Argument parsing can turn an apply_patch command into a
                    // file change. Only final Command rows can spill to disk.
                    let output =
                        codex_item_output(item, complete && activity.kind == ActivityKind::Command);
                    activity.detail = codex_item_detail(item, output.as_deref());
                    if item_type == Some("commandExecution") {
                        // aggregatedOutput is already the command's stdout.
                        // Re-parsing up to 1 MiB as a tool envelope can also
                        // discard real JSON printed by the command itself.
                        activity.output = output;
                    } else {
                        activity = activity.with_output(output);
                    }
                    if stream_state.message.id.is_some() && !stream_state.message.raw.is_empty() {
                        stream_state.pending_activities.push(activity);
                    } else {
                        let _ = events.send(DriverEvent::RichActivity(activity));
                    }
                }
            }
        }
        "turn/completed" => {
            // A new request can finish without turn/started to reset the
            // previous turn's terminal flag. Ignore late duplicates before
            // touching the new request or its deferred interrupt.
            if turn_id.lock().is_none()
                && stream_state.pending_control.lock().opening.is_some()
                && let Some(id) = params.pointer("/turn/id").and_then(Value::as_str)
            {
                let mut history = turn_ids.lock();
                if history.iter().rev().any(|seen| seen == id) {
                    return;
                }
                history.push(id.to_owned());
                if stream_state.turn_finished {
                    stream_state.begin_turn();
                }
            }
            stream_state.flush_activities(events);
            stream_state.message = MessageStream::default();
            stream_state.citations.citation_buffer.clear();
            stream_state.saw_compaction_item = false;
            stream_state.compaction_completed = false;
            stream_state.compaction_error = None;
            stream_state.active_turn_is_compact = false;
            let completed = turn_id.lock().take();
            finish_steers(pending_steers, completed.as_deref(), events);
            if !stream_state.turn_finished {
                stream_state.pending_control.lock().opening = None;
                stream_state.finish_requests(thread_id, completed.as_deref(), commands);
                stream_state.turn_finished = true;
                let status = params
                    .pointer("/turn/status")
                    .and_then(Value::as_str)
                    .unwrap_or("completed");
                let error = params
                    .pointer("/turn/error/message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| {
                        if status == "failed" {
                            stream_state.last_turn_error.take()
                        } else {
                            None
                        }
                    });
                let _ = events.send(DriverEvent::TurnFinished {
                    success: status == "completed",
                    summary: error,
                });
            }
        }
        "thread/status/changed" => {
            // Standalone `thread/compact/start` runs a `contextCompaction` item
            // and transitions the main thread back to `idle` without sending
            // `turn/completed`. Verify `threadId` so subagent threads cannot
            // settle the main turn, and propagate any compaction item failure.
            let current_thread_id = thread_id.lock().clone();
            let same_thread =
                params.get("threadId").and_then(Value::as_str) == current_thread_id.as_deref();
            if same_thread
                && params.pointer("/status/type").and_then(Value::as_str) == Some("idle")
                && (stream_state.active_turn_is_compact || stream_state.compaction_completed)
                && stream_state.saw_compaction_item
            {
                // A standalone compact may have no turn/started at all.
                // Retire its deferred interrupt before an autonomous turn.
                let opening = stream_state
                    .pending_control
                    .lock()
                    .opening
                    .take_if(|opening| opening.compact);
                if opening.is_none() && (stream_state.turn_finished || turn_id.lock().is_none()) {
                    return;
                }
                let summary = stream_state.compaction_error.take();
                let success = summary.is_none();
                stream_state.saw_compaction_item = false;
                stream_state.compaction_completed = false;
                stream_state.active_turn_is_compact = false;
                stream_state.turn_finished = true;
                let completed = turn_id.lock().take();
                stream_state.finish_requests(thread_id, completed.as_deref(), commands);
                finish_steers(pending_steers, completed.as_deref(), events);
                let _ = events.send(DriverEvent::TurnFinished { success, summary });
            }
        }
        "thread/name/updated" => {
            let current_thread_id = thread_id.lock().clone();
            if params.get("threadId").and_then(Value::as_str) == current_thread_id.as_deref() {
                let title = params
                    .get("threadName")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let _ = events.send(DriverEvent::AutoTitleUpdated(title));
            }
        }
        "thread/tokenUsage/updated" => {
            // `last` is the newest model call, so its total is what occupies
            // the context window right now; `total` sums the whole thread.
            let usage = params.get("tokenUsage");
            let tokens = usage
                .and_then(|usage| usage.pointer("/last/totalTokens"))
                .and_then(Value::as_u64)
                .filter(|tokens| *tokens > 0);
            let window = usage
                .and_then(|usage| usage.get("modelContextWindow"))
                .and_then(Value::as_u64)
                .filter(|window| *window > 0);
            if tokens.is_some() || window.is_some() {
                let _ = events.send(DriverEvent::UsageUpdated {
                    context_tokens: tokens,
                    context_window: window,
                });
            }
        }
        "account/rateLimits/updated" => {
            if let Some(plan) = codex_plan_usage(params.get("rateLimits")) {
                let _ = events.send(DriverEvent::PlanUsageUpdated(plan));
            }
        }
        "thread/goal/updated" => {
            if params.get("threadId").and_then(Value::as_str) == thread_id.lock().as_deref()
                && let Some(goal) = params.get("goal").and_then(parse_thread_goal)
            {
                let _ = events.send(DriverEvent::GoalUpdated(Some(goal)));
            }
        }
        "thread/goal/cleared" => {
            if params.get("threadId").and_then(Value::as_str) == thread_id.lock().as_deref() {
                let _ = events.send(DriverEvent::GoalUpdated(None));
            }
        }
        "error" => {
            let Some(message) = params
                .pointer("/error/message")
                .or_else(|| params.get("message"))
                .and_then(Value::as_str)
            else {
                return;
            };
            if stream_state.turn_finished && params.get("turnId").is_some() {
                return;
            }
            stream_state.last_turn_error = Some(message.to_owned());
            if params.get("willRetry").and_then(Value::as_bool) == Some(true) {
                // Codex owns reconnection. Update one activity, keeping the
                // turn open and cancellable until its actual terminal event.
                stream_state.retries += 1;
                let _ = events.send(DriverEvent::Activity {
                    id: Some(format!(
                        "codex-retry:{}",
                        params
                            .get("turnId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                    )),
                    kind: ActivityKind::Tool,
                    title: format!(
                        "{} ({})",
                        tr!("activity.provider_retrying"),
                        stream_state.retries
                    ),
                    detail: Some(message.to_owned()),
                    complete: false,
                });
            } else {
                let _ = events.send(DriverEvent::Error(message.to_owned()));
            }
        }
        "mcpServer/startupStatus/updated"
            if params.get("status").and_then(Value::as_str) == Some("failed") =>
        {
            if let Some(message) = params.get("error").and_then(Value::as_str) {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("MCP");
                let _ = events.send(DriverEvent::Error(format!("{name}: {message}")));
            }
        }
        _ => {}
    }
}

fn codex_user_input_questions(params: &Value) -> Vec<UserInputQuestion> {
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
            let id = question
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("question-{index}"));
            let header = question
                .get("header")
                .and_then(Value::as_str)
                .filter(|header| !header.trim().is_empty())
                .unwrap_or("Question")
                .to_owned();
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
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|description| !description.is_empty())
                            .map(str::to_owned),
                    })
                })
                .collect();
            Some(UserInputQuestion {
                id,
                header,
                question: text.to_owned(),
                options,
                // Codex's current request schema is single-select. Keeping
                // this explicit lets the shared UI support providers that do
                // ask for multiple choices without changing the wire shape.
                multi_select: false,
            })
        })
        .collect()
}

/// Map an `account/rateLimits/updated` snapshot into the panel's plan rows.
/// The primary window is the short lane (300 min on ChatGPT plans), the
/// secondary the weekly one; both carry a percent and a unix reset time.
fn codex_plan_usage(snapshot: Option<&Value>) -> Option<crate::usage::PlanUsage> {
    let snapshot = snapshot?;
    let mut windows = Vec::new();
    for key in ["primary", "secondary"] {
        let Some(window) = snapshot.get(key).filter(|window| !window.is_null()) else {
            continue;
        };
        let Some(percent) = window.get("usedPercent").and_then(Value::as_f64) else {
            continue;
        };
        let minutes = window.get("windowDurationMins").and_then(Value::as_i64);
        windows.push(crate::usage::PlanWindow::with_label_kind(
            crate::usage::PlanWindow::codex_id(key, minutes, None),
            crate::usage::PlanWindowLabel::Period {
                period: crate::usage::PlanWindowPeriod::from_minutes(minutes),
                scope: None,
                prefix: None,
            },
            percent,
            window.get("resetsAt").and_then(Value::as_i64),
        ));
    }
    let credit = crate::usage::codex_credit_balance(&snapshot["credits"]);
    if windows.is_empty() && credit.is_none() {
        return None;
    }
    Some(crate::usage::PlanUsage {
        banked_resets: Vec::new(),
        balances: credit.into_iter().collect(),
        plan_label: crate::usage::openai_plan_label(
            snapshot.get("planType").and_then(Value::as_str),
        ),
        windows,
    })
}

fn parse_codex_review_command(trimmed: &str) -> Option<Value> {
    let rest = if trimmed == "/review" {
        ""
    } else if let Some(after) = trimmed.strip_prefix("/review") {
        let first = after.chars().next()?;
        if !first.is_whitespace() {
            return None;
        }
        after.trim()
    } else {
        return None;
    };
    if rest.is_empty() {
        return Some(json!({ "type": "uncommittedChanges" }));
    }
    if let Some((head, tail)) = rest.split_once(char::is_whitespace) {
        let arg = tail.trim();
        if !arg.is_empty() && !arg.chars().any(char::is_whitespace) {
            if head == "branch" {
                return Some(json!({ "type": "baseBranch", "branch": arg }));
            }
            if head == "commit" {
                return Some(json!({ "type": "commit", "sha": arg }));
            }
        }
    }
    Some(json!({ "type": "custom", "instructions": rest }))
}

fn codex_activity_kind(item: &Value) -> Option<ActivityKind> {
    let item_type = item
        .get("type")
        .and_then(Value::as_str)?
        .to_ascii_lowercase();
    if item_type == "subagentactivity" {
        (item["kind"] == "started").then_some(ActivityKind::Tool)
    } else if item_type.contains("command") {
        Some(
            codex_command_action_presentation(item)
                .map(|(kind, _)| kind)
                .unwrap_or(ActivityKind::Command),
        )
    } else if item_type.contains("filechange") || item_type.contains("patch") {
        Some(ActivityKind::FileChange)
    } else if item_type.contains("websearch") {
        Some(ActivityKind::Search)
    } else if item_type == "contextcompaction" || item_type == "enteredreviewmode" {
        Some(ActivityKind::Plan)
    } else if item_type.contains("plan") || item_type.contains("todo") {
        Some(ActivityKind::Plan)
    } else if item_type.contains("tool") || item_type.contains("collab") {
        Some(
            item.get("tool")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(ActivityKind::from_tool_name)
                .unwrap_or(ActivityKind::Tool),
        )
    } else {
        None
    }
}

fn codex_item_title(item: &Value) -> String {
    if item["type"] == "subAgentActivity" {
        return non_empty_string(item.get("agentPath"))
            .map(str::to_owned)
            .unwrap_or_else(|| tr!("background.subagent"));
    }
    if let Some((_, title)) = codex_command_action_presentation(item) {
        return title;
    }
    if let Some(command) = item.get("command").and_then(Value::as_str) {
        return command.to_owned();
    }
    if let Some(query) = non_empty_string(item.get("query")) {
        return tr!("activity.search_for", query = query);
    }
    if item.get("type").and_then(Value::as_str) == Some("webSearch") {
        return codex_web_search_title(item);
    }
    if item.get("type").and_then(Value::as_str) == Some("mcpToolCall")
        && let Some(title) = item
            .pointer("/arguments/title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
    {
        return title.to_owned();
    }
    if item.get("type").and_then(Value::as_str) == Some("enteredReviewMode") {
        return item
            .get("review")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|review| !review.is_empty())
            .map(|review| tr!("activity.review_with_scope", scope = review))
            .unwrap_or_else(|| tr!("activity.review"));
    }
    if let Some(name) = item.get("tool").and_then(Value::as_str) {
        return split_camel_case(name);
    }
    item.get("type")
        .and_then(Value::as_str)
        .map(split_camel_case)
        .unwrap_or_else(|| tr!("activity.activity"))
}

fn codex_web_search_title(item: &Value) -> String {
    let Some(action) = item.get("action") else {
        return tr!("activity.searched_web");
    };

    match action.get("type").and_then(Value::as_str) {
        Some("search") => {
            if let Some(query) = non_empty_string(action.get("query")) {
                return tr!("activity.search_for", query = query);
            }
            if let Some(query) =
                action
                    .get("queries")
                    .and_then(Value::as_array)
                    .and_then(|queries| {
                        queries
                            .iter()
                            .find_map(|query| non_empty_string(Some(query)))
                    })
            {
                return tr!("activity.search_for", query = query);
            }
            tr!("activity.searched_web")
        }
        Some("openPage") => non_empty_string(action.get("url"))
            .map(|url| tr!("activity.open_url", url = url))
            .unwrap_or_else(|| tr!("activity.opened_web_page")),
        Some("findInPage") => match (
            non_empty_string(action.get("pattern")),
            non_empty_string(action.get("url")),
        ) {
            (Some(pattern), Some(url)) => {
                tr!("activity.find_in_url", pattern = pattern, url = url)
            }
            (Some(pattern), None) => tr!("activity.find_on_page", pattern = pattern),
            (None, Some(url)) => tr!("activity.search_within_url", url = url),
            (None, None) => tr!("activity.searched_within_page"),
        },
        _ => item
            .get("results")
            .and_then(Value::as_array)
            .filter(|results| !results.is_empty())
            .map(|results| {
                if results.len() == 1 {
                    tr!("activity.browsed_page", count = results.len())
                } else {
                    tr!("activity.browsed_pages", count = results.len())
                }
            })
            .unwrap_or_else(|| tr!("activity.browsed_web")),
    }
}

fn non_empty_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn codex_item_detail(item: &Value, output: Option<&str>) -> Option<String> {
    if codex_item_failed(item)
        && let Some(first_line) =
            output.and_then(|output| output.lines().map(str::trim).find(|line| !line.is_empty()))
    {
        if item["type"] == "commandExecution" && first_line.len() > 4096 {
            return Some(format!(
                "{}…",
                &first_line[..first_line.floor_char_boundary(4093)]
            ));
        }
        return Some(first_line.to_owned());
    }
    if item.get("type").and_then(Value::as_str) == Some("fileChange") {
        return None;
    }
    item.get("cwd")
        .and_then(Value::as_str)
        .or_else(|| item.get("path").and_then(Value::as_str))
        .or_else(|| item.get("status").and_then(Value::as_str))
        .map(str::to_owned)
}

fn codex_item_arguments(item: &Value) -> Option<String> {
    match item.get("type").and_then(Value::as_str) {
        Some("mcpToolCall") => item
            .get("arguments")
            .filter(|value| !value.is_null())
            .and_then(format_activity_json),
        Some("fileChange") => item
            .get("changes")
            .filter(|value| !value.is_null())
            .and_then(format_activity_json),
        Some("commandExecution") => {
            let mut arguments = serde_json::Map::new();
            if let Some(command) = item.get("command") {
                arguments.insert("command".into(), command.clone());
            }
            if let Some(cwd) = item.get("cwd") {
                arguments.insert("cwd".into(), cwd.clone());
            }
            if let Some(action) = codex_single_presentable_command_action(item) {
                arguments.insert("action".into(), action.clone());
            }
            (!arguments.is_empty())
                .then(|| Value::Object(arguments))
                .as_ref()
                .and_then(format_activity_json)
        }
        _ => None,
    }
}

fn codex_single_presentable_command_action(item: &Value) -> Option<&Value> {
    if item.get("type").and_then(Value::as_str) != Some("commandExecution") {
        return None;
    }
    let [action] = item.get("commandActions")?.as_array()?.as_slice() else {
        return None;
    };
    matches!(
        action.get("type").and_then(Value::as_str),
        Some("read" | "listFiles" | "search")
    )
    .then_some(action)
}

fn codex_command_action_presentation(item: &Value) -> Option<(ActivityKind, String)> {
    match codex_single_presentable_command_action(item)?
        .get("type")
        .and_then(Value::as_str)?
    {
        "read" => Some((ActivityKind::FileRead, tr!("activity.read_file"))),
        "listFiles" => Some((ActivityKind::FileList, tr!("activity.list_files"))),
        "search" => Some((ActivityKind::FileSearch, tr!("activity.search_files"))),
        _ => None,
    }
}

const COMMAND_OUTPUT_BYTES: usize = 1024 * 1024;

fn command_result(output: &str, exit: Option<i64>) -> Option<String> {
    const OMITTED: &str = "\n\n… output truncated …\n\n";
    let output = output.trim();
    if output.is_empty() {
        return exit.map(|code| tr!("activity.exit_code", code = code));
    }
    // Preserve both the opening context and final diagnostics. Include the
    // omission notice and localized exit status in the daemon's byte budget.
    let suffix = exit
        .map(|code| tr!("activity.output_with_exit_code", output = "", code = code))
        .unwrap_or_default();
    let budget = COMMAND_OUTPUT_BYTES - suffix.len();
    let mut result = String::with_capacity(output.len().min(budget) + suffix.len());
    if output.len() > budget {
        let room = budget - OMITTED.len();
        let head = output.floor_char_boundary(room / 2);
        let tail = output.ceil_char_boundary(output.len() - room / 2);
        result.push_str(&output[..head]);
        result.push_str(OMITTED);
        result.push_str(&output[tail..]);
    } else {
        result.push_str(output);
    }
    result.push_str(&suffix);
    Some(result)
}

fn codex_item_output(item: &Value, completed_command: bool) -> Option<String> {
    match item.get("type").and_then(Value::as_str) {
        Some("mcpToolCall") => {
            if let Some(message) = item.pointer("/error/message").and_then(Value::as_str) {
                return non_empty_activity_text(message.to_owned());
            }
            let result = item.get("result").filter(|value| !value.is_null())?;
            if let Some(structured) = result
                .get("structuredContent")
                .filter(|value| !value.is_null())
            {
                return format_activity_json(structured);
            }
            result
                .get("content")
                .filter(|value| !value.is_null())
                .and_then(|content| {
                    let text_items = content
                        .as_array()?
                        .iter()
                        .filter(|item| !is_image_content_item(item));
                    let output = text_items
                        .filter_map(|item| {
                            if item.get("type").and_then(Value::as_str) == Some("text") {
                                item.get("text").and_then(Value::as_str).map(str::to_owned)
                            } else {
                                format_activity_json(item)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    non_empty_activity_text(output)
                })
        }
        Some("commandExecution") => {
            let output = item
                .get("aggregatedOutput")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let exit = item.get("exitCode").and_then(Value::as_i64);
            if completed_command {
                return command_result(output, exit);
            }
            let text = match (output.trim().is_empty(), exit) {
                (false, Some(exit)) => tr!(
                    "activity.output_with_exit_code",
                    output = output.trim_end(),
                    code = exit
                ),
                (false, None) => output.trim_end().to_owned(),
                (true, Some(exit)) => tr!("activity.exit_code", code = exit),
                (true, None) => return None,
            };
            non_empty_activity_text(text)
        }
        _ => None,
    }
}

fn codex_item_image_urls(item: &Value) -> Vec<String> {
    let content = match item.get("type").and_then(Value::as_str) {
        Some("mcpToolCall") => item.pointer("/result/content"),
        _ => None,
    };
    content
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(image_content_url)
        .collect()
}

fn image_content_url(item: &Value) -> Option<String> {
    let item_type = item.get("type").and_then(Value::as_str);
    if !matches!(item_type, Some("inputImage" | "image")) {
        return None;
    }
    item.get("imageUrl")
        .or_else(|| item.get("image_url"))
        .or_else(|| item.get("url"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            let data = item.get("data").and_then(Value::as_str)?;
            let mime_type = item
                .get("mimeType")
                .or_else(|| item.get("mime_type"))
                .and_then(Value::as_str)
                .unwrap_or("image/png");
            Some(format!("data:{mime_type};base64,{data}"))
        })
}

fn is_image_content_item(item: &Value) -> bool {
    matches!(
        item.get("type").and_then(Value::as_str),
        Some("inputImage" | "image")
    )
}

fn codex_item_failed(item: &Value) -> bool {
    item.get("status").and_then(Value::as_str) == Some("failed")
        || item.get("success").and_then(Value::as_bool) == Some(false)
        || item.get("error").is_some_and(|error| !error.is_null())
        || item
            .get("exitCode")
            .and_then(Value::as_i64)
            .is_some_and(|code| code != 0)
}

fn format_activity_json(value: &Value) -> Option<String> {
    serde_json::to_string_pretty(value)
        .ok()
        .and_then(non_empty_activity_text)
}

fn non_empty_activity_text(value: String) -> Option<String> {
    const MAX_CHARS: usize = 16_000;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() > MAX_CHARS
        && let Some((end, _)) = trimmed.char_indices().nth(MAX_CHARS)
    {
        let mut truncated = trimmed[..end].to_owned();
        truncated.push_str("\n\n… output truncated");
        return Some(truncated);
    }
    Some(if trimmed.len() == value.len() {
        value
    } else {
        trimmed.to_owned()
    })
}

fn rpc_id_string(value: &Value) -> String {
    // The wire id can be an i64 or a string, but the host challenge id is
    // always a string. Escape ambiguous strings, including the escape itself.
    match value.as_str() {
        Some(id) if id.starts_with(':') || id.parse::<i64>().is_ok() => format!(":{id}"),
        Some(id) => id.to_owned(),
        None => value.to_string(),
    }
}

fn parse_rpc_id(value: &str) -> Value {
    if let Some(id) = value.strip_prefix(':') {
        return Value::String(id.to_owned());
    }
    value
        .parse::<i64>()
        .map(Value::from)
        .unwrap_or_else(|_| Value::String(value.to_owned()))
}

fn split_camel_case(value: &str) -> String {
    let mut output = String::with_capacity(value.len() + 4);
    for (index, character) in value.chars().enumerate() {
        if character == '_' || character == '-' {
            if !output.ends_with(' ') {
                output.push(' ');
            }
            continue;
        }
        if index > 0 && character.is_ascii_uppercase() {
            output.push(' ');
        }
        output.push(character);
    }
    let mut characters = output.chars();
    characters
        .next()
        .map(|first| first.to_uppercase().collect::<String>() + characters.as_str())
        .unwrap_or_else(|| "Activity".into())
}

fn clean_stderr(line: &str) -> String {
    line.split_once(": ")
        .map(|(_, message)| message.to_owned())
        .unwrap_or_else(|| line.to_owned())
}

fn is_visible_stderr_notice(line: &str) -> bool {
    let lowercase = line.to_ascii_lowercase();
    if lowercase.contains("transport channel closed")
        || lowercase.contains("missing authorization header")
    {
        return false;
    }
    line.contains(" ERROR ")
        || lowercase.starts_with("error:")
        || line.contains('⚠')
        || lowercase.contains("fatal")
        || lowercase.contains("warning")
        || lowercase.contains("no such file or directory")
        || lowercase.contains("mcp startup incomplete")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn start_script(
        script: &str,
    ) -> (
        CodexDriver,
        crossbeam_channel::Receiver<DriverEvent>,
        PathBuf,
    ) {
        use std::os::unix::fs::PermissionsExt as _;
        let cwd = std::env::temp_dir().join(format!("launcher-codex-{}", Uuid::new_v4()));
        fs::create_dir_all(&cwd).unwrap();
        let binary = cwd.join("codex");
        fs::write(&binary, script).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        let (events, received) = crate::driver::test_event_channel();
        let driver = CodexDriver::start(
            DriverStartOptions {
                binary,
                cwd: cwd.clone(),
                mode: RuntimeMode::Ask,
                model: None,
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
                agent_preset: None,
                computer_use_enabled: false,
                provider_cursor: Some(ProviderResumeCursor::Codex {
                    thread_id: "t".to_owned(),
                }),
            },
            events,
        )
        .unwrap();
        (driver, received, cwd)
    }

    #[cfg(unix)]
    #[test]
    fn codex_routes_simultaneous_requests_by_wire_id_and_discards_withdrawn_answers() {
        let (driver, events, cwd) = start_script(
            r#"#!/bin/sh
while IFS= read -r line; do
    case "$line" in
        *'"method":"thread/resume"'*) echo '{"id":1,"result":{"thread":{"id":"t"}}}' ;;
        *'"method":"turn/start"'*)
            echo '{"method":"turn/started","params":{"threadId":"t","turn":{"id":"one"}}}'
            echo '{"id":7,"method":"item/fileChange/requestApproval","params":{"threadId":"t","turnId":"one","grantRoot":"/tmp/root"}}'
            echo '{"id":"7","method":"item/permissions/requestApproval","params":{"threadId":"child","turnId":"child-turn","permissions":{"network":{"enabled":true},"fileSystem":{"read":["/tmp/demo"]}}}}'
            echo '{"method":"serverRequest/resolved","params":{"threadId":"t","requestId":"7"}}'
            echo '{"method":"serverRequest/resolved","params":{"threadId":"t","requestId":7}}'
            ;;
        *'"result":'*)
            printf '%s\n' "$line" >> replies
            echo '{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"one","status":"completed"}}}'
            exit 0
            ;;
    esac
done
"#,
        );
        driver.prompt("go".into());
        let next = || events.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(next(), DriverEvent::Connected { .. }));
        assert!(matches!(next(), DriverEvent::TurnStarted));
        assert!(
            matches!(next(), DriverEvent::Permission {request_id,detail,..} if request_id=="7" && detail.contains("/tmp/root"))
        );
        assert!(
            matches!(next(), DriverEvent::Permission {request_id,options,..} if request_id==":7" && options.len()==5)
        );
        assert!(matches!(next(), DriverEvent::RequestResolved {request_id} if request_id=="7"));
        driver.respond("7".to_owned(), "accept".to_owned());
        driver.respond(":7".to_owned(), "network".to_owned());
        assert!(matches!(
            next(),
            DriverEvent::TurnFinished { success: true, .. }
        ));
        assert!(matches!(next(), DriverEvent::ProcessExited));
        let reply: Value =
            serde_json::from_str(&fs::read_to_string(cwd.join("replies")).unwrap()).unwrap();
        assert_eq!(
            reply,
            json!({"id":"7","result":{"permissions":{"network":{"enabled":true}},"scope":"turn"}})
        );
        fs::remove_dir_all(cwd).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn codex_exit_flushes_steers_before_notifying_the_daemon() {
        let (driver, events, cwd) = start_script(
            r#"#!/bin/sh
while IFS= read -r line; do
    case "$line" in
        *'"method":"thread/resume"'*) echo '{"id":1,"result":{"thread":{"id":"t"}}}' ;;
        *'"method":"turn/start"'*)
            echo '{"method":"turn/started","params":{"threadId":"t","turn":{"id":"one"}}}'
            ;;
        *'"method":"turn/steer"'*)
            printf '%s\n' "$line" > steer
            exit 0
            ;;
    esac
done
"#,
        );
        let next = || events.recv_timeout(Duration::from_secs(3)).unwrap();
        driver.prompt("start".into());
        assert!(matches!(next(), DriverEvent::Connected { .. }));
        assert!(matches!(next(), DriverEvent::TurnStarted));
        driver.steer("focus".into());
        assert!(
            matches!(next(), DriverEvent::SteerUnconfirmed { message, .. } if message == "focus")
        );
        assert!(matches!(next(), DriverEvent::ProcessExited));
        let request: Value =
            serde_json::from_str(&fs::read_to_string(cwd.join("steer")).unwrap()).unwrap();
        assert_eq!(request["params"]["expectedTurnId"], "one");
        assert!(
            Uuid::parse_str(request["params"]["clientUserMessageId"].as_str().unwrap()).is_ok()
        );
        fs::remove_dir_all(cwd).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn codex_cancel_before_started_interrupts_the_requested_turn() {
        // Rename is a barrier: the writer has already processed Cancel
        // when the provider finally assigns the turn id.
        let (driver, events, cwd) = start_script(
            r#"#!/bin/sh
while IFS= read -r line; do
    case "$line" in
        *'"method":"thread/resume"'*) echo '{"id":1,"result":{"thread":{"id":"t"}}}' ;;
        *'"method":"turn/start"'*) started=yes ;;
        *'"method":"thread/name/set"'*)
            [ "$started" = yes ] || exit 1
            echo '{"method":"turn/started","params":{"threadId":"t","turn":{"id":"one"}}}'
            ;;
        *'"method":"turn/interrupt"'*'"turnId":"one"'*)
            echo '{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"one","status":"interrupted"}}}'
            exit 0
            ;;
    esac
done
"#,
        );
        driver.prompt("go".into());
        driver.cancel();
        driver.rename("test".into());
        let next = || events.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(next(), DriverEvent::Connected { .. }));
        assert!(matches!(next(), DriverEvent::TurnStarted));
        assert!(matches!(
            next(),
            DriverEvent::TurnFinished { success: false, .. }
        ));
        assert!(matches!(next(), DriverEvent::ProcessExited));
        fs::remove_dir_all(cwd).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn codex_exit_drains_output_without_waiting_for_a_background_process() {
        // Drain the writer's automatic goal probe before exiting. Both
        // output pipes are inherited by a descendant that waits for us.
        let (_driver, events, cwd) = start_script(
            r#"#!/bin/sh
while IFS= read -r line; do
    case "$line" in
        *'"method":"thread/resume"'*) echo '{"id":1,"result":{"thread":{"id":"t"}}}' ;;
        *'"method":"thread/goal/get"'*) break ;;
    esac
done
(
    tries=0
    while [ -f codex ] && [ "$tries" -lt 300 ]; do
        sleep 0.03
        tries=$((tries + 1))
    done
) &
echo '{"method":"turn/started","params":{"threadId":"t","turn":{"id":"one"}}}'
echo '{"method":"item/agentMessage/delta","params":{"threadId":"t","delta":"OK"}}'
printf '{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"one","status":"completed"}}}'
"#,
        );
        let next = || events.recv_timeout(Duration::from_secs(3));
        assert!(matches!(next(), Ok(DriverEvent::Connected { .. })));
        assert!(matches!(next(), Ok(DriverEvent::TurnStarted)));
        assert!(matches!(next(), Ok(DriverEvent::TextDelta(text)) if text == "OK"));
        let finished = next();
        let exit = finished.is_ok().then(next);
        fs::remove_dir_all(cwd).unwrap();
        assert!(matches!(
            finished,
            Ok(DriverEvent::TurnFinished { success: true, .. })
        ));
        assert!(matches!(exit, Some(Ok(DriverEvent::ProcessExited))));
    }

    #[cfg(unix)]
    #[test]
    fn fork_releases_its_writer_before_a_new_driver_sends_a_message() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory =
            std::env::temp_dir().join(format!("launcher-codex-fork-{}", Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let binary = directory.join("codex");
        fs::write(&binary, include_str!("fixtures/codex_fork.sh")).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        let start = |cursor| {
            let (events, received) = crate::driver::test_event_channel();
            let driver = CodexDriver::start(
                DriverStartOptions {
                    binary: binary.clone(),
                    cwd: directory.clone(),
                    mode: RuntimeMode::Ask,
                    model: None,
                    reasoning_effort: None,
                    service_tier: None,
                    context_window: None,
                    agent_preset: None,
                    computer_use_enabled: false,
                    provider_cursor: Some(cursor),
                },
                events,
            )
            .unwrap();
            assert!(matches!(
                received.recv_timeout(Duration::from_secs(5)).unwrap(),
                DriverEvent::Connected { .. }
            ));
            (driver, received)
        };
        let (source, source_events) = start(ProviderResumeCursor::Codex {
            thread_id: "thread-original".to_owned(),
        });

        // A fork error belongs to its caller, not the source transcript.
        assert!(
            source
                .fork(0)
                .unwrap_err()
                .to_string()
                .contains("Cannot fork this turn")
        );
        let cursor = source.fork(1).unwrap();
        assert!(matches!(
            &cursor,
            ProviderResumeCursor::Codex { thread_id } if thread_id == "thread-fork"
        ));
        let (fork, fork_events) = start(cursor);

        for (driver, events) in [(&fork, &fork_events), (&source, &source_events)] {
            driver.prompt("Continue this conversation".into());
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut text = String::new();
            loop {
                match events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap()
                {
                    DriverEvent::TextDelta(delta) => text.push_str(&delta),
                    DriverEvent::TurnFinished { success, .. } => {
                        assert!(success);
                        assert_eq!(text, "OK");
                        break;
                    }
                    DriverEvent::Error(error) => panic!("Codex reported: {error}"),
                    DriverEvent::ProcessExited => panic!("Codex exited before completing the turn"),
                    _ => {}
                }
            }
        }

        drop(fork);
        drop(source);
        for events in [&fork_events, &source_events] {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !matches!(
                events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap(),
                DriverEvent::ProcessExited
            ) {}
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    #[ignore = "requires an installed, authenticated codex"]
    fn codex_fork_preserves_history_and_both_sessions_against_real_cli() {
        let binary = crate::command_env::find_executable("codex").expect("codex is not installed");
        let cwd = std::env::temp_dir().join(format!("launcher-codex-live-fork-{}", Uuid::new_v4()));
        fs::create_dir_all(&cwd).unwrap();
        let start = |cursor| {
            let (events, received) = crate::driver::test_event_channel();
            let driver = CodexDriver::start(
                DriverStartOptions {
                    binary: binary.clone(),
                    cwd: cwd.clone(),
                    mode: RuntimeMode::Ask,
                    model: Some(CODEX_TITLE_MODEL.to_owned()),
                    reasoning_effort: Some("low".to_owned()),
                    service_tier: None,
                    context_window: None,
                    agent_preset: None,
                    computer_use_enabled: false,
                    provider_cursor: cursor,
                },
                events,
            )
            .unwrap();
            (driver, received)
        };
        let prompt = |driver: &CodexDriver,
                      events: &crossbeam_channel::Receiver<DriverEvent>,
                      message: &str| {
            driver.prompt(message.to_owned());
            let deadline = Instant::now() + Duration::from_secs(90);
            let mut text = String::new();
            loop {
                match events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap()
                {
                    DriverEvent::Connected { provider_cursor } => {
                        eprintln!("live fork test cursor: {provider_cursor:?}");
                    }
                    DriverEvent::TextDelta(delta) => text.push_str(&delta),
                    DriverEvent::TurnFinished { success, summary } => {
                        assert!(success, "Codex failed: {summary:?}");
                        return text;
                    }
                    DriverEvent::Error(error) => panic!("Codex reported: {error}"),
                    DriverEvent::ProcessExited => panic!("Codex exited before completing the turn"),
                    _ => {}
                }
            }
        };
        let (source, source_events) = start(None);
        prompt(
            &source,
            &source_events,
            "The current test word is ORCHID. Reply exactly OK. Do not use any tools.",
        );
        prompt(
            &source,
            &source_events,
            "The current test word is now MAPLE. Reply exactly OK. Do not use any tools.",
        );
        let (fork, fork_events) = start(Some(source.fork(1).unwrap()));
        let question =
            "What is the current test word? Reply with only that word. Do not use tools.";
        assert_eq!(prompt(&fork, &fork_events, question).trim(), "ORCHID");
        assert_eq!(prompt(&source, &source_events, question).trim(), "MAPLE");
        drop(fork);
        drop(source);
        for events in [&fork_events, &source_events] {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !matches!(
                events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap(),
                DriverEvent::ProcessExited
            ) {}
        }
        fs::remove_dir_all(cwd).unwrap();
    }

    struct GoalHarness {
        thread_id: Mutex<Option<String>>,
        turn_id: Mutex<Option<String>>,
        turn_ids: Mutex<Vec<String>>,
        steers: Mutex<HashMap<u64, PendingSteer>>,
        background: Mutex<BackgroundRpcState>,
        goals: Mutex<GoalRpcState>,
        commands: Sender<CommandMessage>,
        command_rx: crossbeam_channel::Receiver<CommandMessage>,
        events: crate::driver::DriverEventSender,
        received: crossbeam_channel::Receiver<DriverEvent>,
    }

    impl GoalHarness {
        fn new() -> Self {
            let (events, received) = crate::driver::test_event_channel();
            let (commands, command_rx) = unbounded();
            Self {
                thread_id: Mutex::new(Some("thread-1".to_owned())),
                turn_id: Mutex::new(None),
                turn_ids: Mutex::new(Vec::new()),
                steers: Mutex::new(HashMap::new()),
                background: Mutex::new(BackgroundRpcState::default()),
                goals: Mutex::new(GoalRpcState::default()),
                commands,
                command_rx,
                events,
                received,
            }
        }

        fn handle(&self, value: Value) {
            self.handle_in_turn(value, &mut CodexStreamState::default());
        }

        fn handle_in_turn(&self, value: Value, stream_state: &mut CodexStreamState) {
            handle_codex_message(
                value,
                &self.thread_id,
                &self.turn_id,
                &self.turn_ids,
                &self.steers,
                &self.background,
                &self.goals,
                &self.commands,
                &self.events,
                stream_state,
            );
        }
    }

    #[test]
    fn root_completion_closes_unanswered_child_and_standalone_requests() {
        let h = GoalHarness::new();
        let mut state = CodexStreamState::default();
        let mut send = |value| h.handle_in_turn(value, &mut state);
        send(
            json!({"method":"turn/started","params":{"threadId":"thread-1","turn":{"id":"main"}}}),
        );
        send(json!({"id":1,"method":"item/fileChange/requestApproval",
            "params":{"threadId":"thread-1","turnId":"main"}}));
        send(json!({"id":"1","method":"item/permissions/requestApproval",
            "params":{"threadId":"child","turnId":"sub","permissions":{"network":{"enabled":true}}}}));
        send(json!({"id":2,"method":"mcpServer/elicitation/request",
            "params":{"threadId":"thread-1","turnId":null,"mode":"url","serverName":"demo",
                "url":"https://example.org/login","message":"Sign in"}}));
        send(json!({"id":3,"method":"item/fileChange/requestApproval",
            "params":{"threadId":"child","turnId":"sub"}}));
        send(
            json!({"method":"serverRequest/resolved","params":{"threadId":"child","requestId":3}}),
        );
        send(
            json!({"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"main","status":"completed"}}}),
        );
        let replies = h
            .command_rx
            .try_iter()
            .map(|command| {
                let CommandMessage::ServerReply(value) = command else {
                    panic!("unexpected command")
                };
                value
            })
            .collect::<Vec<_>>();
        assert_eq!(replies.len(), 2);
        assert!(replies.contains(&json!({"id":"1","result":{"permissions":{},"scope":"turn"}})));
        assert!(replies.contains(&json!({"id":2,"result":{"action":"cancel","content":null}})));
        for id in ["1", ":1", "2", "3"] {
            assert!(
                state
                    .pending_control
                    .lock()
                    .requests
                    .respond(id, "accept")
                    .is_none()
            );
        }
    }

    #[test]
    fn approval_ids_preserve_the_provider_rpc_type() {
        // Codex RequestId allows both strings and signed 64-bit integers.
        assert_eq!(rpc_id_string(&json!(48)), "48");
        assert_ne!(rpc_id_string(&json!(48)), rpc_id_string(&json!("48")));
        for id in [
            json!(48),
            json!(-1),
            json!("48"),
            json!("0048"),
            json!(":48"),
            json!("abc"),
        ] {
            assert_eq!(parse_rpc_id(&rpc_id_string(&id)), id);
        }
    }

    #[test]
    fn empty_input_request_gets_a_reply_without_inventing_an_answer() {
        let harness = GoalHarness::new();
        harness.handle(json!({
            "id": "48",
            "method": "item/tool/requestUserInput",
            "params": {"threadId":"thread-1","turnId":"a","itemId":"b","isBlocking":true,"questions":[]}
        }));
        assert!(harness.received.is_empty());
        assert!(matches!(
            harness.command_rx.try_recv(),
            Ok(CommandMessage::ServerReply(value))
                if value == json!({"id":"48","result":{"answers":{}}})
        ));
    }

    #[test]
    fn retries_do_not_settle_or_resubmit_the_turn() {
        let harness = GoalHarness::new();
        let mut state = CodexStreamState::default();
        for (turn, status) in [("a", "completed"), ("b", "failed"), ("c", "interrupted")] {
            let mut send = |method: &str, params: Value| {
                harness.handle_in_turn(json!({"method": method, "params": params}), &mut state)
            };
            send("turn/started", json!({"turn": {"id": turn}}));
            send(
                "turn/completed",
                json!({"turn": {"id": "previous", "status": "failed"}}),
            );
            let mut error = json!({
                "threadId": "thread-1", "turnId": turn, "willRetry": true,
                "error": {"message": "workspace routing discovery failed"}
            });
            send("error", error.clone());
            if status == "failed" {
                error["willRetry"] = json!(false);
                send("error", error);
            }
            send(
                "turn/completed",
                json!({"turn": {"id": turn, "status": status}}),
            );
            send(
                "turn/completed",
                json!({"turn": {"id": turn, "status": "failed"}}),
            );
            let events = harness.received.try_iter().collect::<Vec<_>>();
            assert!(matches!(events[0], DriverEvent::TurnStarted));
            assert!(matches!(
                events[1],
                DriverEvent::Activity {
                    complete: false,
                    ..
                }
            ));
            assert_eq!(events.len(), if status == "failed" { 4 } else { 3 });
            let Some(DriverEvent::TurnFinished { success, summary }) = events.last() else {
                panic!("expected a terminal event");
            };
            assert_eq!(*success, status == "completed");
            assert_eq!(
                summary.as_deref(),
                (status == "failed").then_some("workspace routing discovery failed")
            );
            assert!(harness.command_rx.is_empty());
        }
    }

    fn goal_json() -> Value {
        json!({
            "threadId": "thread-1",
            "objective": "Improve benchmark coverage",
            "status": "active",
            "tokenBudget": 50000,
            "tokensUsed": 12500,
            "timeUsedSeconds": 90,
            "createdAt": 1,
            "updatedAt": 2
        })
    }

    #[test]
    fn goal_set_responses_become_goal_updates() {
        let harness = GoalHarness::new();
        harness.goals.lock().pending.insert(42, PendingGoalRpc::Set);
        harness.handle(json!({"id": 42, "result": {"goal": goal_json()}}));

        let Ok(DriverEvent::GoalUpdated(Some(goal))) = harness.received.try_recv() else {
            panic!("a set response must produce a goal update");
        };
        assert_eq!(goal.objective, "Improve benchmark coverage");
        assert_eq!(goal.status, ThreadGoalStatus::Active);
        assert_eq!(goal.token_budget, Some(50_000));
        assert_eq!(goal.tokens_used, 12_500);
    }

    #[test]
    fn goal_replace_clears_then_chains_the_set() {
        let harness = GoalHarness::new();
        harness.goals.lock().pending.insert(
            7,
            PendingGoalRpc::ClearThenSet {
                objective: Some("New objective".into()),
                status: Some(ThreadGoalStatus::Active),
            },
        );
        harness.handle(json!({"id": 7, "result": {"cleared": true}}));

        assert!(matches!(
            harness.received.try_recv(),
            Ok(DriverEvent::GoalUpdated(None))
        ));
        let Ok(CommandMessage::Goal(GoalOperation::Set {
            objective,
            status,
            replace,
        })) = harness.command_rx.try_recv()
        else {
            panic!("a successful clear must chain the held set");
        };
        assert_eq!(objective.as_deref(), Some("New objective"));
        assert_eq!(status, Some(ThreadGoalStatus::Active));
        assert!(!replace);
    }

    #[test]
    fn goal_notifications_track_only_the_open_thread() {
        let harness = GoalHarness::new();
        harness.handle(json!({
            "method": "thread/goal/updated",
            "params": {"threadId": "thread-1", "turnId": null, "goal": goal_json()}
        }));
        assert!(matches!(
            harness.received.try_recv(),
            Ok(DriverEvent::GoalUpdated(Some(_)))
        ));

        harness.handle(json!({
            "method": "thread/goal/updated",
            "params": {"threadId": "other-thread", "turnId": null, "goal": goal_json()}
        }));
        assert!(harness.received.try_recv().is_err());

        harness.handle(json!({
            "method": "thread/goal/cleared",
            "params": {"threadId": "thread-1"}
        }));
        assert!(matches!(
            harness.received.try_recv(),
            Ok(DriverEvent::GoalUpdated(None))
        ));
    }

    #[test]
    fn quiet_goal_probe_failure_marks_goals_unsupported_silently() {
        let harness = GoalHarness::new();
        harness
            .goals
            .lock()
            .pending
            .insert(9, PendingGoalRpc::Get { quiet: true });
        harness.handle(json!({"id": 9, "error": {"code": -32601, "message": "Method not found"}}));

        assert!(harness.goals.lock().unsupported);
        assert!(harness.received.try_recv().is_err());
    }

    #[test]
    fn user_goal_mutation_failures_surface_the_provider_error() {
        let harness = GoalHarness::new();
        harness
            .goals
            .lock()
            .pending
            .insert(11, PendingGoalRpc::Clear);
        harness.handle(json!({
            "id": 11,
            "error": {"message": "ephemeral thread does not support goals: thread-1"}
        }));

        let Ok(DriverEvent::Error(message)) = harness.received.try_recv() else {
            panic!("a failed clear must surface the provider error");
        };
        assert!(message.contains("ephemeral thread"));
    }

    #[test]
    fn goal_set_params_omit_unchanged_fields() {
        let params = goal_set_params("thread-1", None, Some(ThreadGoalStatus::Paused));
        assert_eq!(params["threadId"], "thread-1");
        assert_eq!(params["status"], "paused");
        assert!(params.get("objective").is_none());

        let params = goal_set_params(
            "thread-1",
            Some("Ship it".into()),
            Some(ThreadGoalStatus::UsageLimited),
        );
        assert_eq!(params["objective"], "Ship it");
        // Codex's own camelCase status vocabulary crosses the wire.
        assert_eq!(params["status"], "usageLimited");
    }

    #[test]
    fn parses_current_app_server_user_input_questions() {
        let questions = codex_user_input_questions(&json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "questions": [{
                "id": "deployment",
                "header": "Environment",
                "question": "Where should this deploy?",
                "options": [{
                    "label": "Preview",
                    "description": "Create a preview deployment"
                }],
                "isOther": true,
                "isSecret": false
            }]
        }));

        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].id, "deployment");
        assert_eq!(questions[0].header, "Environment");
        assert_eq!(questions[0].options[0].label, "Preview");
        assert!(!questions[0].multi_select);
    }

    #[test]
    fn normalizes_structured_and_plain_codex_titles() {
        assert_eq!(
            normalize_codex_title("\"Fix Provider Task Titles\"").as_deref(),
            Some("Fix Provider Task Titles")
        );
        assert_eq!(
            normalize_codex_title("Title: **Repair title updates.**").as_deref(),
            Some("Repair title updates")
        );
        assert_eq!(normalize_codex_title("```\n\n```"), None);
    }

    #[test]
    fn only_the_matching_started_main_turn_can_trigger_a_title() {
        let h = GoalHarness::new();
        let mut state = CodexStreamState::default();
        let opening = |id, prompt: &str| OpeningTurn {
            request_id: id,
            compact: false,
            cancel_requested: false,
            title_prompt: Some(prompt.into()),
        };
        {
            let mut rpc = state.pending_control.lock();
            rpc.turns
                .insert(11, (PendingTurnKind::Prompt, Instant::now()));
            rpc.opening = Some(opening(11, "rejected prompt"));
        }
        h.handle_in_turn(
            json!({"id":11,"error":{"message":"invalid model"}}),
            &mut state,
        );
        assert!(state.pending_control.lock().opening.is_none());
        let start = |thread: &str, id: &str| {
            json!({
                "method":"turn/started","params":{"threadId":thread,"turn":{"id":id}}
            })
        };
        h.handle_in_turn(start("thread-1", "automatic"), &mut state);
        assert!(state.started_title_prompt.is_none());
        state.pending_control.lock().opening = Some(opening(12, "fresh prompt"));
        h.handle_in_turn(start("thread-2", "child"), &mut state);
        h.handle_in_turn(start("thread-1", "automatic"), &mut state);
        assert!(state.started_title_prompt.is_none());
        h.handle_in_turn(start("thread-1", "new"), &mut state);
        assert_eq!(
            state.started_title_prompt.take().as_deref(),
            Some("fresh prompt")
        );
    }

    #[cfg(unix)]
    #[test]
    fn title_worker_returns_on_start_rejection_and_counts_only_its_thread() {
        use std::os::unix::fs::PermissionsExt as _;
        let cwd = std::env::temp_dir().join(format!("launcher-title-{}", Uuid::new_v4()));
        fs::create_dir_all(&cwd).unwrap();
        let binary = cwd.join("codex");
        fs::write(&binary, r#"#!/bin/sh
while IFS= read -r line; do
    case "$line" in
        *'"method":"thread/start"'*) echo '{"id":1,"result":{"thread":{"id":"title"}}}' ;;
        *'"method":"turn/start"'*)
            echo '{"method":"thread/tokenUsage/updated","params":{"threadId":"title","tokenUsage":{"last":{"totalTokens":80}}}}'
            echo '{"method":"thread/tokenUsage/updated","params":{"threadId":"other","tokenUsage":{"last":{"totalTokens":900}}}}'
            echo '{"id":2,"error":{"message":"model unavailable"}}'
            # The server never sends turn/completed after rejecting turn/start.
            exit 0
            ;;
    esac
done
"#).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        let mut tokens = None;
        let result = run_title_request(&binary, &cwd, "prompt", &mut tokens);
        fs::remove_dir_all(cwd).unwrap();
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("model unavailable")
        );
        assert_eq!(tokens, Some(80));
    }

    #[test]
    fn title_workers_cap_parallel_cli_and_drop_excess_without_waiting() {
        let jobs = title_workers();
        let (entered, starts) = unbounded();
        let (release, finished) = bounded::<()>(0);
        for _ in 0..TITLE_WORKERS {
            let started = entered.clone();
            let wait = finished.clone();
            jobs.send(Box::new(move || {
                let _ = started.send(());
                let _ = wait.recv();
            }))
            .unwrap();
        }
        for _ in 0..TITLE_WORKERS {
            starts.recv_timeout(Duration::from_secs(3)).unwrap();
        }
        for _ in 0..TITLE_BACKLOG {
            jobs.try_send(Box::new(|| {})).unwrap();
        }
        assert!(jobs.try_send(Box::new(|| {})).is_err());
        drop(release);
    }

    #[test]
    fn title_prompt_is_bounded_before_copying_and_preserves_utf8() {
        let text = format!("{}你好", "a".repeat(MAX_TITLE_PROMPT_BYTES - 1));
        assert_eq!(title_prompt(&text).len(), MAX_TITLE_PROMPT_BYTES - 1);
        assert_eq!(title_prompt("你好"), "你好");
    }

    #[test]
    fn title_generation_uses_luna_low_and_only_the_user_message() {
        let thread = codex_title_thread_params(Path::new("/tmp/project"));
        let turn = codex_title_turn_params("title-thread", "Fix task titles");

        assert_eq!(thread["model"], "gpt-5.6-luna");
        assert_eq!(turn["effort"], "low");
        assert_eq!(
            turn["input"],
            json!([{"type":"text","text":"Fix task titles"}])
        );
    }

    #[test]
    #[ignore = "requires an installed, authenticated codex"]
    fn codex_title_generation_against_the_real_cli() {
        let binary = crate::command_env::find_executable("codex").expect("codex is not installed");
        let title = generate_codex_title(
            &binary,
            &std::env::temp_dir(),
            "Find why provider-generated task titles never replace the first prompt and fix it.",
        )
        .expect("Codex should generate a task title");
        assert!(!title.is_empty());
        assert!(title.chars().count() <= 80);
    }

    #[test]
    fn turns_request_readable_reasoning_summaries() {
        let params = turn_start_params(
            "thread-1",
            "Inspect the failure".into(),
            "never",
            "user",
            "danger-full-access",
        );

        assert_eq!(params["summary"], "auto");
        assert_eq!(params["threadId"], "thread-1");
        assert_eq!(params["input"][0]["text"], "Inspect the failure");
    }

    #[test]
    fn access_modes_match_codex_permission_profiles() {
        assert_eq!(
            codex_permissions(RuntimeMode::Ask),
            ("untrusted", "read-only", "user")
        );
        assert_eq!(
            codex_permissions(RuntimeMode::AutoAcceptEdits),
            ("on-request", "workspace-write", "user")
        );
        assert_eq!(
            codex_permissions(RuntimeMode::Auto),
            ("on-request", "workspace-write", "auto_review")
        );
        assert_eq!(
            codex_permissions(RuntimeMode::FullAccess),
            ("never", "danger-full-access", "user")
        );
    }

    fn session_options(mode: RuntimeMode, model: &str) -> SessionOptions {
        SessionOptions {
            mode,
            model: Some(model.to_owned()),
            reasoning_effort: None,
            service_tier: None,
            context_window: None,
        }
    }

    #[test]
    fn model_changes_reach_the_running_thread_but_mode_changes_ask_for_a_restart() {
        let (commands, command_rx) = unbounded();
        let driver = CodexDriver {
            commands,
            binary: PathBuf::from("codex"),
            cwd: std::env::temp_dir(),
            mode: RuntimeMode::FullAccess,
            computer_use_process_directory: None,
            computer_use_server_path: None,
            computer_use_preview_monitor: None,
        };

        assert!(driver.apply_options(session_options(RuntimeMode::FullAccess, "gpt-5-codex")));
        assert!(matches!(
            command_rx.try_recv(),
            Ok(CommandMessage::Options(_))
        ));

        // This changes the sandbox the running thread was opened with.
        assert!(!driver.apply_options(session_options(RuntimeMode::Ask, "gpt-5-codex")));
        assert!(command_rx.try_recv().is_err());
    }

    #[test]
    fn missing_launcher_dependencies_are_visible() {
        assert!(is_visible_stderr_notice(
            "env: node: No such file or directory"
        ));
    }

    #[test]
    fn startup_configuration_errors_are_visible() {
        assert!(is_visible_stderr_notice(
            "Error: error loading default config after config error: invalid transport"
        ));
    }

    #[test]
    fn computer_use_command_configuration_follows_the_setting() {
        let mut disabled = Command::new("/usr/bin/true");
        configure_computer_use_command(&mut disabled, None);
        let disabled_arguments = disabled
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(disabled_arguments.is_empty());
        assert!(
            disabled
                .get_envs()
                .all(|(name, _)| { !name.to_string_lossy().starts_with("LAUNCHER_COMPUTER_USE_") })
        );

        let config = CodexComputerUseConfig {
            server_path: PathBuf::from("/tmp/launcher-computer-use-server"),
            server: toml_string("/tmp/launcher-computer-use-server"),
            repl: toml_string("/tmp/launcher"),
            skill_root: PathBuf::from("/tmp/launcher-computer-use-skill"),
            process_directory: PathBuf::from("/tmp/launcher-computer-use-processes"),
            process_directory_config: toml_string("/tmp/launcher-computer-use-processes"),
        };
        let mut enabled = Command::new("/usr/bin/true");
        configure_computer_use_command(&mut enabled, Some(&config));
        let enabled_arguments = enabled
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        // The raw helper must never be registered as a Codex MCP server: the
        // Launcher REPL owns it and exposes only `cua` inside JavaScript.
        assert!(
            !enabled_arguments
                .iter()
                .any(|argument| argument.contains("mcp_servers.launcher_computer_use"))
        );
        assert!(
            enabled_arguments
                .iter()
                .any(|argument| argument.contains("mcp_servers.launcher_js_repl.command"))
        );
        assert!(
            enabled_arguments
                .iter()
                .any(|argument| { argument == "mcp_servers.launcher_js_repl.args=[]" })
        );
        assert!(
            enabled_arguments
                .iter()
                .any(|argument| argument == DISABLE_EXTERNAL_COMPUTER_USE_PLUGIN)
        );
        assert!(
            enabled_arguments
                .iter()
                .any(|argument| argument == DISABLE_EXTERNAL_COMPUTER_USE_MCP)
        );
        assert!(
            enabled_arguments
                .iter()
                .any(|argument| argument == DISABLE_EXTERNAL_COMPUTER_USE_SKILL)
        );
        assert!(
            enabled_arguments
                .iter()
                .any(|argument| argument == DISABLE_CODEX_NODE_REPL)
        );
        assert!(
            enabled_arguments
                .iter()
                .any(|argument| argument == DISABLE_CODEX_NODE_REPL_COMMAND)
        );
        assert!(
            enabled
                .get_envs()
                .any(|(name, _)| { name.to_string_lossy() == "LAUNCHER_COMPUTER_USE_SERVER" })
        );
    }

    #[test]
    fn computer_use_process_registry_accepts_only_pid_files() {
        let directory = std::env::temp_dir().join(format!(
            "launcher-computer-use-process-test-{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(directory.join("456")).unwrap();
        fs::write(directory.join("123"), []).unwrap();
        fs::write(directory.join("not-a-pid"), []).unwrap();

        let processes = computer_use_runtime::registered_processes(&directory);
        assert_eq!(processes.len(), 1);
        assert_eq!(processes[0].0, 123);
        assert_eq!(processes[0].1, directory.join("123"));

        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn computer_use_cleanup_verifies_the_registered_executable() {
        let current = fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        assert_eq!(
            computer_use_runtime::process_executable(std::process::id() as i32),
            Some(current)
        );
    }

    #[test]
    fn provider_thread_names_are_forwarded_only_for_the_current_thread() {
        let thread_id = Mutex::new(None);
        let turn_id = Mutex::new(None);
        let turn_ids = Mutex::new(Vec::new());
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let (goal_commands, _goal_command_rx) = unbounded();
        let (event_tx, event_rx) = unbounded();
        let mut stream_state = CodexStreamState::default();
        let mut send = |value| {
            handle_codex_message(
                value,
                &thread_id,
                &turn_id,
                &turn_ids,
                &pending_steers,
                &background_rpcs,
                &goal_rpcs,
                &goal_commands,
                &event_tx,
                &mut stream_state,
            );
        };

        // `thread/start` and `thread/resume` both return the current name.
        send(json!({
            "id": 1,
            "result": {
                "thread": {
                    "id": "thread-1",
                    "name": "Initial provider title",
                    "turns": []
                }
            }
        }));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::AutoTitleUpdated(Some(title)) if title == "Initial provider title"
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::Connected {
                provider_cursor: Some(ProviderResumeCursor::Codex { thread_id })
            } if thread_id == "thread-1"
        ));

        // Exact notification shape from Codex's generated app-server protocol.
        send(json!({
            "method": "thread/name/updated",
            "params": {"threadId": "thread-1", "threadName": "Updated provider title"}
        }));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            DriverEvent::AutoTitleUpdated(Some(title)) if title == "Updated provider title"
        ));

        send(json!({
            "method": "thread/name/updated",
            "params": {"threadId": "another-thread", "threadName": "Not ours"}
        }));
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn reasoning_parts_are_separated_from_each_other() {
        // Codex numbers reasoning parts but sends no separator with the deltas, so
        // appending them verbatim runs the headers together as `**one****two**`.
        let thread_id = Mutex::new(Some("thread-1".to_owned()));
        let turn_id = Mutex::new(Some("turn-1".to_owned()));
        let turn_ids = Mutex::new(vec!["turn-1".to_owned()]);
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let (goal_commands, _goal_command_rx) = unbounded();
        let (event_tx, event_rx) = unbounded();
        let mut stream_state = CodexStreamState::default();

        let deltas = [
            (0, "**Evaluating cleanup**"),
            (1, "**Analyzing methods**"),
            (1, " and detection"),
        ];
        for (summary_index, delta) in deltas {
            handle_codex_message(
                json!({
                    "method": "item/reasoning/summaryTextDelta",
                    "params": {
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "itemId": "item-1",
                        "summaryIndex": summary_index,
                        "delta": delta,
                    }
                }),
                &thread_id,
                &turn_id,
                &turn_ids,
                &pending_steers,
                &background_rpcs,
                &goal_rpcs,
                &goal_commands,
                &event_tx,
                &mut stream_state,
            );
        }

        let mut reasoning = String::new();
        while let Ok(event) = event_rx.try_recv() {
            match event {
                DriverEvent::ReasoningDelta(delta) => reasoning.push_str(&delta),
                other => panic!("expected reasoning deltas, got {other:?}"),
            }
        }

        assert_eq!(
            reasoning,
            "**Evaluating cleanup**\n\n**Analyzing methods** and detection"
        );
    }

    #[test]
    fn steer_requires_matching_echo_and_only_commits_once_in_either_order() {
        for ack_first in [true, false] {
            let h = GoalHarness::new();
            *h.turn_id.lock() = Some("turn-9".into());
            h.steers.lock().insert(50, test_steer("focus"));
            let ack = json!({"id":50,"result":{"turnId":"turn-9"}});
            let echo = |turn: &str, client: &str, method: &str| {
                json!({
                    "method":method, "params":{"threadId":"thread-1","turnId":turn,
                    "item":{"type":"userMessage","id":"message","clientId":client,"content":[{"type":"text","text":"focus"}]}}
                })
            };
            if ack_first {
                h.handle(ack.clone());
            }
            h.handle(echo("turn-8", "client", "item/started"));
            h.handle(echo("turn-9", "other", "item/started"));
            assert!(h.received.is_empty());
            h.handle(echo("turn-9", "client", "item/started"));
            if !ack_first {
                h.handle(ack);
            }
            h.handle(echo("turn-9", "client", "item/completed"));
            assert!(
                matches!(h.received.try_recv(), Ok(DriverEvent::SteerAccepted{message}) if message=="focus")
            );
            assert!(h.received.is_empty());
            assert!(h.steers.lock().is_empty());
        }
    }

    fn test_steer(message: &str) -> PendingSteer {
        PendingSteer {
            turn_id: "turn-9".into(),
            client_id: "client".into(),
            message: message.into(),
        }
    }

    #[test]
    fn interrupted_turn_leaves_ack_without_echo_unconfirmed() {
        let h = GoalHarness::new();
        *h.turn_id.lock() = Some("turn-9".into());
        h.steers.lock().insert(50, test_steer("focus"));
        h.handle(json!({"id":50,"result":{"turnId":"turn-9"}}));
        h.handle(json!({"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-9","status":"interrupted"}}}));
        assert!(
            matches!(h.received.try_recv(), Ok(DriverEvent::SteerUnconfirmed {message,..}) if message=="focus")
        );
        assert!(matches!(
            h.received.try_recv(),
            Ok(DriverEvent::TurnFinished { success: false, .. })
        ));
        assert!(h.steers.lock().is_empty());
    }

    #[test]
    fn steer_rpc_errors_fall_back_to_a_rejected_steer() {
        let thread_id = Mutex::new(Some("thread-1".to_owned()));
        let turn_id = Mutex::new(Some("turn-9".to_owned()));
        let turn_ids = Mutex::new(vec!["turn-9".to_owned()]);
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let (goal_commands, _goal_command_rx) = unbounded();
        pending_steers.lock().insert(51, test_steer("Steer me"));
        let (event_tx, event_rx) = unbounded();
        let mut stream_state = CodexStreamState::default();

        handle_codex_message(
            json!({"id": 51, "error": {"message": "expected turn mismatch"}}),
            &thread_id,
            &turn_id,
            &turn_ids,
            &pending_steers,
            &background_rpcs,
            &goal_rpcs,
            &goal_commands,
            &event_tx,
            &mut stream_state,
        );

        assert!(pending_steers.lock().is_empty());
        match event_rx.try_recv().unwrap() {
            DriverEvent::SteerRejected { message, reason } => {
                assert_eq!(message, "Steer me");
                assert_eq!(reason, "expected turn mismatch");
            }
            other => panic!("expected a rejected steer, got {other:?}"),
        }
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn fork_turn_selection_keeps_the_requested_completed_prefix() {
        let turns = vec!["turn-1".into(), "turn-2".into(), "turn-3".into()];

        assert_eq!(fork_last_turn_id(&turns, 0), Ok("turn-3".into()));
        assert_eq!(fork_last_turn_id(&turns, 2), Ok("turn-1".into()));
        assert!(fork_last_turn_id(&turns, 3).is_err());
        assert!(fork_last_turn_id(&turns, usize::MAX).is_err());
    }

    #[test]
    fn native_stdout_stays_literal_and_reclassified_edits_keep_inline_limits() {
        let h = GoalHarness::new();
        let command = |command: &str, output: &str| {
            h.handle(
                json!({"method":"item/completed", "params":{"threadId":"thread-1",
                "item":{"id":"cmd","type":"commandExecution","status":"completed",
                    "command":command,"aggregatedOutput":output}}}),
            );
            h.received
                .try_iter()
                .find_map(|event| match event {
                    DriverEvent::RichActivity(activity) => Some(activity),
                    _ => None,
                })
                .unwrap()
        };
        let json_text = json!({"stdout":"example","metadata":"x".repeat(64*1024)}).to_string();
        let activity = command("cat result.json", &json_text);
        assert_eq!(activity.kind, ActivityKind::Command);
        assert_eq!(activity.output.as_deref(), Some(json_text.as_str()));
        let activity = command(
            "apply_patch <<'PATCH'\n*** Begin Patch\n*** Update File: src/one.rs\n@@\n-old\n+new\n*** End Patch\nPATCH",
            &json_text,
        );
        assert_eq!(activity.kind, ActivityKind::FileChange);
        let inline = activity.output.unwrap();
        assert!(inline.ends_with("output truncated"));
        assert!(inline.len() < 16_100);
    }

    #[test]
    fn completed_commands_retain_diagnostics_without_duplicating_large_results() {
        let item = json!({
            "type":"commandExecution","id":"cmd","exitCode":11,
            "aggregatedOutput": format!("start{}last line", "🚀".repeat(COMMAND_OUTPUT_BYTES / 4)),
        });
        let result = codex_item_output(&item, true).unwrap();
        assert!(result.len() <= COMMAND_OUTPUT_BYTES);
        assert!(result.len() > COMMAND_OUTPUT_BYTES - 16);
        assert!(result.starts_with("start"));
        assert!(result.contains("output truncated"));
        assert!(result.contains("last line"));
        assert!(result.ends_with(&tr!("activity.exit_code", code = 11)));
        assert!(codex_item_detail(&item, Some(&result)).unwrap().len() <= 4096);
        let mirror = codex_command_work(&item, true).unwrap();
        assert!(!mirror.background);
        assert!(mirror.output_truncated);
        let output = mirror.output.unwrap();
        assert!(output.len() <= 64 * 1024 && output.ends_with("last line"));
        let ordinary = "a".repeat(32 * 1024);
        let item = json!({"type":"commandExecution","aggregatedOutput":ordinary});
        assert_eq!(codex_item_output(&item, true).unwrap(), ordinary);
        assert!(codex_item_output(&item, false).unwrap().len() < 16_100);
    }

    #[test]
    fn background_terminal_snapshot_preserves_native_control_ids() {
        let item = codex_background_terminal(&json!({
            "itemId": "item-7",
            "processId": "process-9",
            "command": "bun run dev",
            "cwd": "/tmp/project",
            "osPid": 123,
            "cpuPercent": 1.5,
            "rssKb": 4096
        }))
        .unwrap();
        assert_eq!(item.key.provider_id, "item-7");
        assert_eq!(item.control_id.as_deref(), Some("process-9"));
        assert_eq!(item.status, BackgroundWorkStatus::Running);
        assert!(item.background && item.can_stop);
    }

    #[test]
    fn background_terminal_list_responses_reconcile_the_registry() {
        let thread_id = Mutex::new(Some("thread-1".to_owned()));
        let turn_id = Mutex::new(None);
        let turn_ids = Mutex::new(Vec::new());
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let (goal_commands, _goal_command_rx) = unbounded();
        background_rpcs.lock().lists.insert(70);
        let (event_tx, event_rx) = unbounded();
        let mut stream_state = CodexStreamState::default();

        handle_codex_message(
            json!({
                "id": 70,
                "result": {"data": [{
                    "itemId": "item-7",
                    "processId": "process-9",
                    "command": "bun run dev",
                    "cwd": "/tmp/project"
                }]}
            }),
            &thread_id,
            &turn_id,
            &turn_ids,
            &pending_steers,
            &background_rpcs,
            &goal_rpcs,
            &goal_commands,
            &event_tx,
            &mut stream_state,
        );

        let DriverEvent::BackgroundWork(BackgroundWorkEvent::ReconcileProcesses { items }) =
            event_rx.try_recv().unwrap()
        else {
            panic!("the terminal snapshot should be reconciled");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].control_id.as_deref(), Some("process-9"));
        assert!(background_rpcs.lock().lists.is_empty());
    }

    #[test]
    fn concurrent_children_cannot_split_an_answer_or_settle_the_main_turn() {
        let h = GoalHarness::new();
        let mut state = CodexStreamState::default();
        let mut send = |method: &str, params: Value| {
            h.handle_in_turn(json!({"method":method,"params":params}), &mut state);
        };
        send(
            "turn/started",
            json!({"threadId":"thread-1","turn":{"id":"root"}}),
        );
        send(
            "item/completed",
            json!({"threadId":"thread-1","turnId":"root","item":{
                "type":"collabAgentToolCall","id":"spawn-1","tool":"spawnAgent","status":"completed",
                "senderThreadId":"thread-1","receiverThreadIds":["a","b"],"agentsStates":{"a":{"status":"pendingInit"}},
                "prompt":"Inspect files","model":"worker"
            }}),
        );
        send(
            "item/agentMessage/delta",
            json!({"threadId":"thread-1","turnId":"root","itemId":"message","delta":"before "}),
        );
        for id in ["a", "b"] {
            send("turn/started", json!({"threadId":id,"turn":{"id":"work"}}));
            send(
                "item/started",
                json!({"threadId":id,"turnId":"work","item":{"type":"commandExecution","id":"shared","command":"pwd"}}),
            );
            send(
                "item/completed",
                json!({"threadId":id,"turnId":"work","item":{"type":"commandExecution","id":"shared","command":"pwd","aggregatedOutput":"dir"}}),
            );
            send(
                "item/reasoning/summaryTextDelta",
                json!({"threadId":id,"turnId":"work","delta":"private"}),
            );
            send(
                "thread/tokenUsage/updated",
                json!({"threadId":id,"tokenUsage":{"last":{"totalTokens":777}}}),
            );
            send(
                "item/agentMessage/delta",
                json!({"threadId":id,"turnId":"work","itemId":"message","delta":"report "}),
            );
            send(
                "item/completed",
                json!({"threadId":id,"turnId":"work","item":{"type":"agentMessage","id":"message","text":format!("report {id}")}}),
            );
            send(
                "turn/completed",
                json!({"threadId":id,"turn":{"id":"work","status":"completed"}}),
            );
        }
        send(
            "item/agentMessage/delta",
            json!({"threadId":"thread-1","turnId":"old","itemId":"x","delta":"stale"}),
        );
        send(
            "item/agentMessage/delta",
            json!({"threadId":"thread-1","turnId":"root","itemId":"message","delta":"after"}),
        );
        send(
            "item/completed",
            json!({"threadId":"thread-1","turnId":"root","item":{"type":"agentMessage","id":"message","text":"before after"}}),
        );
        assert_eq!(h.turn_id.lock().as_deref(), Some("root"));
        let mut messages = vec![];
        let mut log = HashMap::<String, String>::new();
        let mut done = HashSet::new();
        for event in h.received.try_iter() {
            match event {
                DriverEvent::TurnStarted => {}
                DriverEvent::TextDelta(text) => messages.push(text),
                DriverEvent::RichActivity(a) => assert_eq!(a.source_id.as_deref(), Some("spawn-1")),
                DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta { key, delta }) => {
                    assert_eq!(key.kind, BackgroundWorkKind::Subagent);
                    log.entry(key.provider_id).or_default().push_str(&delta);
                }
                DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(item)) => {
                    assert_eq!(item.origin_activity_id.as_deref(), Some("spawn-1"));
                    if item.status == BackgroundWorkStatus::Completed {
                        done.insert(item.key.provider_id);
                    }
                }
                other => panic!("unexpected foreground event: {other:?}"),
            }
        }
        assert_eq!(messages, ["before ", "after"]);
        for id in ["a", "b"] {
            assert!(done.contains(id));
            assert_eq!(log[id], format!("› pwd\ndir\nreport {id}\n\n"));
        }
    }

    #[test]
    fn child_output_keeps_full_tool_text_and_flushes_partial_messages_at_eof() {
        let h = GoalHarness::new();
        let mut state = CodexStreamState::default();
        let mut send = |method: &str, params: Value| {
            h.handle_in_turn(json!({"method":method,"params":params}), &mut state);
        };
        send(
            "turn/started",
            json!({"threadId":"thread-1","turn":{"id":"parent"}}),
        );
        send(
            "turn/started",
            json!({"threadId":"helper","turn":{"id":"child","rootTurnId":"parent"}}),
        );
        let large = "文件内容".repeat(15_000);
        send(
            "item/commandExecution/outputDelta",
            json!({
                "threadId":"helper","turnId":"child","itemId":"cmd","delta":large
            }),
        );
        send(
            "item/completed",
            json!({"threadId":"helper","turnId":"child","item":{
                "id":"cmd","type":"commandExecution","aggregatedOutput": format!("{large}末尾")
            }}),
        );
        send(
            "item/completed",
            json!({"threadId":"helper","turnId":"child","item":{
                "id":"cmd2","type":"commandExecution","aggregatedOutput":large
            }}),
        );
        send(
            "item/completed",
            json!({"threadId":"helper","turnId":"child","item":{
                "id":"tool","type":"mcpToolCall","result":{"content":[{"type":"text","text":large},
                    {"type":"image","data":"hidden"}],"_meta":{"private":"secret"}}
            }}),
        );
        send(
            "item/agentMessage/delta",
            json!({"threadId":"helper","turnId":"child","itemId":"m","delta":"部分回复"}),
        );
        state.subagents.flush(&h.events);
        let mut output = String::new();
        for event in h.received.try_iter() {
            match event {
                DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta { key, delta }) => {
                    assert_eq!(key.provider_id, "helper");
                    assert!(delta.len() <= 64 * 1024);
                    output.push_str(&delta);
                }
                DriverEvent::TurnStarted
                | DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(_)) => {}
                _ => panic!("unexpected foreground output"),
            }
        }
        assert_eq!(output, format!("{large}末尾\n{large}\n{large}\n部分回复"));
    }

    #[test]
    fn v2_child_can_start_before_spawn_and_only_its_exact_turn_can_be_interrupted() {
        let h = GoalHarness::new();
        let mut state = CodexStreamState::default();
        let mut send = |method: &str, params: Value| {
            h.handle_in_turn(json!({"method":method,"params":params}), &mut state)
        };
        send(
            "turn/started",
            json!({"threadId":"thread-1","turn":{"id":"root"}}),
        );
        send(
            "turn/started",
            json!({"threadId":"agent","turn":{"id":"child-1","rootTurnId":"root"}}),
        );
        send(
            "item/completed",
            json!({"threadId":"thread-1","turnId":"root","item":{"type":"subAgentActivity","agentThreadId":"agent","agentPath":"/root/check","kind":"started","id":"spawn","model":"worker"}}),
        );
        send(
            "item/completed",
            json!({"threadId":"agent","turnId":"child-1","item":{"type":"subAgentActivity","agentThreadId":"nested","agentPath":"/root/check/nested","kind":"started","id":"spawn2"}}),
        );
        send(
            "turn/completed",
            json!({"threadId":"thread-1","turn":{"id":"root","status":"completed"}}),
        );
        let key = BackgroundWorkKey::new(BackgroundWorkKind::Subagent, "agent");
        let stop = |turn: &str| h.background.lock().stop(70, "thread-1", key.clone(), turn);
        assert!(stop("root").is_none());
        assert_eq!(
            stop("child-1").unwrap(),
            json!({"id":70,"method":"turn/interrupt","params":{"threadId":"agent","turnId":"child-1"}})
        );
        send(
            "turn/completed",
            json!({"threadId":"agent","turn":{"id":"child-1","status":"interrupted"}}),
        );
        assert!(stop("child-1").is_none());
        send(
            "turn/started",
            json!({"threadId":"agent","turn":{"id":"child-2"}}),
        );
        send(
            "turn/started",
            json!({"threadId":"agent","turn":{"id":"child-1"}}),
        );
        send(
            "turn/completed",
            json!({"threadId":"agent","turn":{"id":"child-1","status":"completed"}}),
        );
        send(
            "item/completed",
            json!({"threadId":"thread-1","turnId":"root","item":{"type":"subAgentActivity","agentThreadId":"agent","kind":"interrupted","id":"late"}}),
        );
        h.handle_in_turn(
            json!({"id":70,"error":{"message":"stale interrupt"}}),
            &mut state,
        );
        assert!(stop("child-1").is_none());
        assert!(stop("child-2").is_some());
        let items = h
            .received
            .try_iter()
            .filter_map(|event| match event {
                DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(item)) => Some(item),
                DriverEvent::BackgroundWork(BackgroundWorkEvent::StopFailed { .. }) => {
                    panic!("a stale stop failed on the next turn")
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            items
                .iter()
                .any(|i| i.key.provider_id == "nested" && i.parent_id.as_deref() == Some("agent"))
        );
        assert!(
            items
                .iter()
                .any(|i| i.status == BackgroundWorkStatus::Stopped)
        );
        let latest = items.last().unwrap();
        assert!(latest.can_stop);
        assert_eq!(latest.title, "/root/check");
        assert_eq!(latest.control_id.as_deref(), Some("child-2"));
    }

    #[test]
    fn replayed_frames_do_not_split_an_open_message() {
        for (late_method, late_params) in [
            (
                "item/agentMessage/delta",
                json!({"itemId":"prev","delta":"old"}),
            ),
            (
                "item/started",
                json!({"item":{"id":"prev","type":"agentMessage","text":"old"}}),
            ),
            ("turn/started", json!({"turn":{"id":"now"}})),
            ("turn/started", json!({"turn":{"id":"old-turn"}})),
        ] {
            let h = GoalHarness::new();
            let mut state = CodexStreamState::default();
            for (method, params) in [
                ("turn/started", json!({"turn":{"id":"old-turn"}})),
                ("turn/completed", json!({"turn":{"id":"old-turn"}})),
                ("turn/started", json!({"turn":{"id":"now"}})),
                (
                    "item/completed",
                    json!({"item":{"id":"prev","type":"agentMessage","text":"old"}}),
                ),
                (
                    "item/agentMessage/delta",
                    json!({"itemId":"msg","delta":"前半句"}),
                ),
                (
                    "item/started",
                    json!({"item":{"id":"cmd","type":"commandExecution","command":"pwd"}}),
                ),
                (late_method, late_params),
                (
                    "item/agentMessage/delta",
                    json!({"itemId":"msg","delta":"后半句","turnId":"now"}),
                ),
                (
                    "item/completed",
                    json!({"item":{"id":"msg","type":"agentMessage","text":"前半句后半句。"},"turnId":"now"}),
                ),
            ] {
                h.handle_in_turn(json!({"method":method,"params":params}), &mut state);
            }
            let rows = h
                .received
                .try_iter()
                .filter_map(|e| match e {
                    DriverEvent::TextDelta(text) => Some(text),
                    DriverEvent::RichActivity(a) => a.source_id,
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                rows,
                ["old", "前半句", "后半句", "。", "cmd"],
                "{late_method}"
            );
        }
    }

    #[test]
    fn message_item_retains_prefix_and_final_suffix_across_same_thread_tool() {
        let h = GoalHarness::new();
        let mut state = CodexStreamState::default();
        for (method, params) in [
            (
                "item/started",
                json!({"item":{"id":"m","type":"agentMessage","text":"A"}}),
            ),
            ("item/agentMessage/delta", json!({"itemId":"m","delta":"B"})),
            (
                "item/started",
                json!({"item":{"id":"cmd","type":"commandExecution","command":"pwd"}}),
            ),
            ("item/agentMessage/delta", json!({"itemId":"m","delta":"C"})),
            (
                "item/completed",
                json!({"item":{"id":"m","type":"agentMessage","text":"ABCD"}}),
            ),
            (
                "item/completed",
                json!({"item":{"id":"m","type":"agentMessage","text":"ABCD"}}),
            ),
            (
                "item/completed",
                json!({"item":{"id":"m2","type":"agentMessage","text":"E"}}),
            ),
        ] {
            h.handle_in_turn(json!({"method":method,"params":params}), &mut state);
        }
        let rows = h
            .received
            .try_iter()
            .filter_map(|e| match e {
                DriverEvent::TextDelta(text) => Some(text),
                DriverEvent::RichActivity(a) => a.source_id,
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(rows, ["A", "B", "C", "D", "cmd", "E"]);
    }

    #[test]
    fn legacy_deltas_without_item_id_are_not_duplicated_by_completion() {
        let mut stream = MessageStream::default();
        assert!(stream.delta(None, "前半句"));
        let snapshot = json!({"id":"message", "text":"前半句和后半句"});
        assert_eq!(stream.snapshot(&snapshot, true), Some("和后半句"));
        assert_eq!(stream.snapshot(&snapshot, true), None);
    }

    #[test]
    fn collab_agent_states_become_subagent_work() {
        let items = codex_subagent_work(&json!({
            "type": "collabAgentToolCall",
            "id": "collab-1",
            "tool": "spawnAgent",
            "prompt": "Inspect the parser\nand report back",
            "senderThreadId": "root-thread",
            "agentsStates": {
                "agent-thread": {"status": "running", "message": "Reading source"}
            }
        }));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].key.kind, BackgroundWorkKind::Subagent);
        assert_eq!(items[0].key.provider_id, "agent-thread");
        assert_eq!(items[0].origin_activity_id.as_deref(), Some("collab-1"));
        assert_eq!(items[0].status, BackgroundWorkStatus::Running);
    }

    #[test]
    fn web_search_titles_never_end_with_an_empty_query() {
        let batch_open = json!({
            "type": "webSearch",
            "query": "",
            "action": { "type": "other" },
            "results": [{ "url": "https://openai.com" }, { "url": "https://deepseek.com" }]
        });
        let nested_query = json!({
            "type": "webSearch",
            "query": "",
            "action": { "type": "search", "queries": ["GPT-5.6 Luna official"] }
        });

        assert_eq!(codex_item_title(&batch_open), "Browsed 2 pages");
        assert_eq!(
            codex_item_title(&nested_query),
            "Search for GPT-5.6 Luna official"
        );
    }

    #[test]
    fn web_search_titles_describe_open_and_find_actions() {
        let open = json!({
            "type": "webSearch",
            "query": "",
            "action": { "type": "openPage", "url": "https://openai.com" }
        });
        let find = json!({
            "type": "webSearch",
            "query": "",
            "action": {
                "type": "findInPage",
                "pattern": "pricing",
                "url": "https://openai.com"
            }
        });

        assert_eq!(codex_item_title(&open), "Open https://openai.com");
        assert_eq!(
            codex_item_title(&find),
            "Find pricing in https://openai.com"
        );
    }

    #[test]
    fn mcp_activity_keeps_native_server_and_tool_names() {
        let thread_id = Mutex::new(Some("thread-1".to_owned()));
        let turn_id = Mutex::new(Some("turn-9".to_owned()));
        let turn_ids = Mutex::new(vec!["turn-9".to_owned()]);
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let (goal_commands, _goal_command_rx) = unbounded();
        let (event_tx, event_rx) = unbounded();
        let mut stream_state = CodexStreamState::default();
        for method in ["item/started", "item/completed"] {
            handle_codex_message(
                json!({
                    "method": method, "params": {
                        "threadId": "thread-1", "turnId": "turn-9", "item": {
                            "id": "cua-call", "type": "mcpToolCall", "server": "launcher_js_repl", "tool": "js",
                            "arguments": {"title": "List running apps via CUA", "code": "cua.list_apps()"}
                        }
                    }
                }),
                &thread_id,
                &turn_id,
                &turn_ids,
                &pending_steers,
                &background_rpcs,
                &goal_rpcs,
                &goal_commands,
                &event_tx,
                &mut stream_state,
            );
            let DriverEvent::RichActivity(item) = event_rx.try_recv().unwrap() else {
                panic!("expected a tool activity");
            };
            assert_eq!(item.title, "List running apps via CUA");
            assert_eq!(item.tool_name.as_deref(), Some("js"));
            assert_eq!(item.mcp_server.as_deref(), Some("launcher_js_repl"));
            assert_eq!(item.complete, method == "item/completed");
        }
    }

    #[test]
    fn mcp_tool_title_prefers_the_human_facing_argument() {
        let titled = json!({
            "type": "mcpToolCall",
            "server": "launcher_js_repl",
            "tool": "js",
            "arguments": {
                "title": "Inspect Helium browser",
                "code": "cua.list_windows({})"
            }
        });
        let untitled = json!({
            "type": "mcpToolCall",
            "server": "launcher_js_repl",
            "tool": "js",
            "arguments": { "code": "cua.list_apps()" }
        });

        assert_eq!(codex_item_title(&titled), "Inspect Helium browser");
        assert_eq!(codex_item_title(&untitled), "Js");
    }

    #[test]
    fn mcp_file_tools_use_the_shared_file_presentation_metadata() {
        let item = json!({
            "id": "read-1",
            "type": "mcpToolCall",
            "server": "filesystem",
            "tool": "read_file",
            "arguments": {"path": "/tmp/launcher/src/model.rs"},
            "status": "inProgress"
        });

        let kind = codex_activity_kind(&item).expect("MCP call should be an activity");
        let activity = ActivityItem::new(
            Some("read-1".into()),
            kind,
            codex_item_title(&item),
            None,
            false,
        )
        .with_arguments(codex_item_arguments(&item))
        .with_activity_source(Some(&item));

        assert_eq!(activity.kind, ActivityKind::FileRead);
        assert_eq!(
            activity.display_target.as_deref(),
            Some("/tmp/launcher/src/model.rs")
        );
    }

    #[test]
    fn command_actions_use_semantic_file_presentation() {
        for (action, expected_kind, expected_title, expected_target) in [
            (
                json!({
                    "type": "read",
                    "command": "sed -n '12,20p' crates/launcher-core/src/driver/codex.rs",
                    "name": "codex.rs",
                    "path": "/tmp/launcher/crates/launcher-core/src/driver/codex.rs"
                }),
                ActivityKind::FileRead,
                tr!("activity.read_file"),
                "/tmp/launcher/crates/launcher-core/src/driver/codex.rs",
            ),
            (
                json!({
                    "type": "listFiles",
                    "command": "rg --files crates/launcher-core/src",
                    "path": "crates/launcher-core/src"
                }),
                ActivityKind::FileList,
                tr!("activity.list_files"),
                "crates/launcher-core/src",
            ),
            (
                json!({
                    "type": "search",
                    "command": "rg commandActions crates/launcher-core/src",
                    "query": "commandActions",
                    "path": "crates/launcher-core/src"
                }),
                ActivityKind::FileSearch,
                tr!("activity.search_files"),
                "commandActions",
            ),
        ] {
            let item = json!({
                "id": "command-1",
                "type": "commandExecution",
                "command": action["command"],
                "cwd": "/tmp/launcher",
                "commandActions": [action],
                "status": "completed"
            });

            let kind = codex_activity_kind(&item).expect("command should be an activity");
            let activity = ActivityItem::new(
                Some("command-1".into()),
                kind,
                codex_item_title(&item),
                None,
                true,
            )
            .with_arguments(codex_item_arguments(&item))
            .with_activity_source(Some(&item));

            assert_eq!(activity.kind, expected_kind);
            assert_eq!(activity.title, expected_title);
            assert_eq!(activity.display_target.as_deref(), Some(expected_target));
        }
    }

    #[test]
    fn unknown_or_compound_command_actions_keep_the_raw_command() {
        for command_actions in [
            json!([{"type": "unknown", "command": "sed -i '' file.txt"}]),
            json!([
                {
                    "type": "search",
                    "command": "rg needle src",
                    "query": "needle",
                    "path": "src"
                },
                {
                    "type": "read",
                    "command": "cat src/main.rs",
                    "name": "main.rs",
                    "path": "/tmp/launcher/src/main.rs"
                }
            ]),
        ] {
            let item = json!({
                "type": "commandExecution",
                "command": "inspect files",
                "cwd": "/tmp/launcher",
                "commandActions": command_actions
            });

            assert_eq!(codex_activity_kind(&item), Some(ActivityKind::Command));
            assert_eq!(codex_item_title(&item), "inspect files");
        }
    }

    #[test]
    fn file_change_arguments_preserve_provider_diff_metadata() {
        let item = json!({
            "id": "patch-1",
            "type": "fileChange",
            "changes": [{
                "path": "src/app.rs",
                "kind": {"type": "update"},
                "diff": "@@ -1 +1,2 @@\n-old\n+new\n+more"
            }],
            "status": "completed"
        });

        let arguments = codex_item_arguments(&item).expect("file changes should be retained");
        let activity = ActivityItem::new(
            Some("patch-1".into()),
            ActivityKind::FileChange,
            codex_item_title(&item),
            None,
            true,
        )
        .with_arguments(Some(arguments));

        assert_eq!(activity.file_changes.len(), 1);
        assert_eq!(activity.file_changes[0].path, "src/app.rs");
        assert_eq!(activity.file_changes[0].additions, Some(2));
        assert_eq!(activity.file_changes[0].deletions, Some(1));
        assert_eq!(codex_item_detail(&item, None), None);
    }

    #[test]
    fn citation_markers_become_stable_markdown_links_across_deltas() {
        let mut state = Citations::default();
        state.capture_citations(&json!({
            "type": "webSearch",
            "results": [
                { "ref_id": "turn3view0", "url": "https://openai.com/model" },
                { "ref_id": "turn2view2", "url": "https://deepseek.com/model" }
            ]
        }));

        assert_eq!(state.rewrite_citation_delta("Claim.\u{e200}ci"), "Claim.");
        assert_eq!(
            state.rewrite_citation_delta(
                "te\u{e202}turn3view0\u{e202}turn2view2\u{e201}\nNext. \u{e200}cite\u{e202}turn2view2\u{e201}"
            ),
            "[1](https://openai.com/model) [2](https://deepseek.com/model)\nNext. [2](https://deepseek.com/model)"
        );
        assert!(state.citation_buffer.is_empty());
    }

    #[test]
    fn unknown_citation_markers_are_removed() {
        let mut state = Citations::default();

        assert_eq!(
            state.rewrite_citation_delta("Claim.\u{e200}cite\u{e202}turn9search0\u{e201} After."),
            "Claim. After."
        );
    }

    #[test]
    fn mcp_image_content_is_removed_from_text_and_kept_as_an_image() {
        let item = json!({
            "type": "mcpToolCall",
            "result": {
                "content": [
                    {"type": "text", "text": "Screenshot captured."},
                    {"type": "image", "mimeType": "image/png", "data": "aGVsbG8="}
                ]
            }
        });

        assert_eq!(
            codex_item_output(&item, false).as_deref(),
            Some("Screenshot captured.")
        );
        assert_eq!(
            codex_item_image_urls(&item),
            vec!["data:image/png;base64,aGVsbG8=".to_owned()]
        );
    }

    #[test]
    fn rate_limit_snapshots_become_plan_rows() {
        // Shape from the app-server protocol schema (v2): RateLimitSnapshot.
        let snapshot = json!({
            "planType": "plus",
            "credits": {"hasCredits": true, "unlimited": false, "balance": "3.25"},
            "primary": {"usedPercent": 37, "windowDurationMins": 300, "resetsAt": 1_800_000_000},
            "secondary": {"usedPercent": 8, "windowDurationMins": 10080, "resetsAt": 1_800_500_000}
        });

        let plan = codex_plan_usage(Some(&snapshot)).expect("both windows should map");
        assert_eq!(plan.balances, [crate::usage::PlanBalance::credits(3.25)]);
        assert_eq!(plan.plan_label.as_deref(), Some("Plus"));
        assert_eq!(
            plan.windows
                .iter()
                .map(|window| (window.label.as_str(), window.percent, window.resets_at))
                .collect::<Vec<_>>(),
            [
                ("5-hour limit", 37.0, Some(1_800_000_000)),
                ("Weekly limit", 8.0, Some(1_800_500_000)),
            ]
        );

        assert!(codex_plan_usage(Some(&json!({"planType": "plus"}))).is_none());
        assert!(codex_plan_usage(None).is_none());
    }

    #[test]
    fn parse_codex_review_command_maps_targets() {
        assert_eq!(
            parse_codex_review_command("/review"),
            Some(json!({"type": "uncommittedChanges"}))
        );
        assert_eq!(
            parse_codex_review_command("/review   "),
            Some(json!({"type": "uncommittedChanges"}))
        );
        assert_eq!(
            parse_codex_review_command("/review branch main"),
            Some(json!({"type": "baseBranch", "branch": "main"}))
        );
        assert_eq!(
            parse_codex_review_command("/review commit abc1234"),
            Some(json!({"type": "commit", "sha": "abc1234"}))
        );
        assert_eq!(
            parse_codex_review_command("/review focus on error handling"),
            Some(json!({"type": "custom", "instructions": "focus on error handling"}))
        );
        // Natural language starting with "branch" or "commit" stays custom instructions.
        assert_eq!(
            parse_codex_review_command("/review branch switching logic in git.rs"),
            Some(json!({"type": "custom", "instructions": "branch switching logic in git.rs"}))
        );
        assert_eq!(
            parse_codex_review_command("/review commit message formatting"),
            Some(json!({"type": "custom", "instructions": "commit message formatting"}))
        );
        assert_eq!(parse_codex_review_command("/reviews"), None);
        assert_eq!(parse_codex_review_command("please /review"), None);
    }

    #[test]
    fn completion_without_started_after_a_finished_turn_retires_only_its_own_cancel() {
        let harness = GoalHarness::new();
        let mut state = CodexStreamState::default();
        let started = |id: &str| json!({"method":"turn/started","params":{"turn":{"id":id}}});
        let completed = |id: &str| json!({"method":"turn/completed","params":{"turn":{"id":id}}});
        harness.handle_in_turn(started("a"), &mut state);
        harness.handle_in_turn(completed("a"), &mut state);
        assert_eq!(harness.received.try_iter().count(), 2);

        state.pending_control.lock().opening = Some(OpeningTurn {
            request_id: 12,
            compact: false,
            cancel_requested: true,
            title_prompt: None,
        });
        harness.handle_in_turn(completed("a"), &mut state);
        assert!(harness.received.is_empty());
        assert!(state.pending_control.lock().opening.is_some());

        harness.handle_in_turn(completed("b"), &mut state);
        harness.handle_in_turn(completed("b"), &mut state);
        harness.handle_in_turn(started("c"), &mut state);
        assert!(harness.command_rx.is_empty(), "cancel escaped to turn C");
        assert_eq!(*harness.turn_ids.lock(), ["a", "b", "c"]);
        assert!(matches!(
            harness.received.try_iter().collect::<Vec<_>>().as_slice(),
            [DriverEvent::TurnFinished { .. }, DriverEvent::TurnStarted]
        ));
    }

    #[test]
    fn a_terminal_without_started_does_not_cancel_a_later_autonomous_turn() {
        for terminal in ["compact", "error", "completed"] {
            let harness = GoalHarness::new();
            let mut state = CodexStreamState::default();
            let compact = terminal == "compact";
            {
                let mut control = state.pending_control.lock();
                control.opening = Some(OpeningTurn {
                    request_id: 12,
                    compact,
                    cancel_requested: true,
                    title_prompt: Some("stale prompt".into()),
                });
                let kind = if compact {
                    PendingTurnKind::Compact
                } else {
                    PendingTurnKind::Prompt
                };
                control.turns.insert(12, (kind, Instant::now()));
            }
            let mut send = |frame| harness.handle_in_turn(frame, &mut state);
            if terminal == "error" {
                send(json!({"id":12, "error":{"message":"rejected"}}));
            } else if compact {
                send(json!({"id":12, "result":{}}));
                send(
                    json!({"method":"item/completed","params":{"item":{"type":"contextCompaction","id":"cmp"}}}),
                );
                send(
                    json!({"method":"thread/status/changed","params":{"threadId":"thread-1","status":{"type":"idle"}}}),
                );
            } else {
                send(json!({"method":"turn/completed","params":{"turn":{"id":"old"}}}));
            }
            assert!(
                harness
                    .received
                    .try_iter()
                    .any(|e| matches!(e, DriverEvent::TurnFinished { .. }))
            );
            send(
                json!({"method":"turn/started","params":{"threadId":"thread-1","turn":{"id":"next"}}}),
            );
            assert!(harness.command_rx.is_empty(), "{terminal}");
            assert!(state.started_title_prompt.is_none(), "{terminal}");
        }
    }

    #[test]
    fn codex_compact_turn_settles_on_idle_without_turn_completed() {
        let thread_id = Mutex::new(Some("thread-1".to_owned()));
        let turn_id = Mutex::new(None);
        let turn_ids = Mutex::new(Vec::new());
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let (commands, _command_rx) = unbounded();
        let (events, event_rx) = unbounded();
        let mut stream_state = CodexStreamState::default();

        for frame in [
            json!({"method": "turn/started", "params": {"turn": {"id": "turn-compact"}}}),
            json!({
                "method": "item/started",
                "params": {"item": {"type": "contextCompaction", "id": "cmp-1"}}
            }),
            json!({
                "method": "item/completed",
                "params": {"item": {"type": "contextCompaction", "id": "cmp-1"}}
            }),
            // A different thread going idle must not settle the main thread.
            json!({
                "method": "thread/status/changed",
                "params": {"threadId": "subagent-thread", "status": {"type": "idle"}}
            }),
            json!({
                "method": "thread/status/changed",
                "params": {"threadId": "thread-1", "status": {"type": "idle"}}
            }),
        ] {
            handle_codex_message(
                frame,
                &thread_id,
                &turn_id,
                &turn_ids,
                &pending_steers,
                &background_rpcs,
                &goal_rpcs,
                &commands,
                &events,
                &mut stream_state,
            );
        }

        assert!(matches!(event_rx.recv().unwrap(), DriverEvent::TurnStarted));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::RichActivity(item) if !item.complete
        ));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::RichActivity(item) if item.complete
        ));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: true, .. }
        ));
        assert!(turn_id.lock().is_none());
    }

    #[test]
    fn codex_rpc_errors_only_settle_tracked_turns_not_renames() {
        let thread_id = Mutex::new(Some("thread-1".to_owned()));
        let turn_id = Mutex::new(None);
        let turn_ids = Mutex::new(Vec::new());
        let pending_steers = Mutex::new(HashMap::new());
        let background_rpcs = Mutex::new(BackgroundRpcState::default());
        let goal_rpcs = Mutex::new(GoalRpcState::default());
        let (commands, _command_rx) = unbounded();
        let (events, event_rx) = unbounded();
        let mut stream_state = CodexStreamState::default();
        stream_state
            .pending_control
            .lock()
            .renames
            .insert(11, Instant::now());
        stream_state
            .pending_control
            .lock()
            .turns
            .insert(12, (PendingTurnKind::Compact, Instant::now()));

        // Failed rename while idle emits Error only (NO spurious TurnFinished).
        handle_codex_message(
            json!({"id": 11, "error": {"message": "rename rejected"}}),
            &thread_id,
            &turn_id,
            &turn_ids,
            &pending_steers,
            &background_rpcs,
            &goal_rpcs,
            &commands,
            &events,
            &mut stream_state,
        );
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::Error(msg) if msg == "rename rejected"
        ));
        assert!(event_rx.try_recv().is_err());

        // Failed tracked compact RPC settles TurnFinished { success: false }.
        handle_codex_message(
            json!({"id": 12, "error": {"message": "compact unavailable"}}),
            &thread_id,
            &turn_id,
            &turn_ids,
            &pending_steers,
            &background_rpcs,
            &goal_rpcs,
            &commands,
            &events,
            &mut stream_state,
        );
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::Error(msg) if msg == "compact unavailable"
        ));
        assert!(matches!(
            event_rx.recv().unwrap(),
            DriverEvent::TurnFinished { success: false, .. }
        ));
    }
}
