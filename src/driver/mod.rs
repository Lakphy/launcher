//! Desktop proxy for the provider runtime owned by `launcher-daemon`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::computer_use::ComputerToolRequest;
use crate::model::{
    BackgroundWorkKey, DriverEvent, ProviderKind, ProviderResumeCursor, RuntimeEventCursor,
};
use crossbeam_channel::{Sender, bounded, select};
use parking_lot::Mutex;

pub use launcher_client::driver::{
    DriverControl, DriverEventSender, DriverHandle, DriverStartOptions, SessionOptions,
    event_channel,
};

pub(crate) fn start_remote(
    daemon: launcher_client::DaemonSupervisor,
    session_id: uuid::Uuid,
    provider: ProviderKind,
    options: DriverStartOptions,
    events: DriverEventSender,
) -> anyhow::Result<(uuid::Uuid, DriverHandle)> {
    let client = daemon.client();
    let runtime_id = uuid::Uuid::new_v4();
    let command = launcher_client::Command::Start {
        options: launcher_client::WireDriverStartOptions {
            provider: launcher_client::encode_enum(provider)?,
            binary: options.binary,
            cwd: options.cwd,
            mode: launcher_client::encode_enum(options.mode)?,
            model: options.model,
            reasoning_effort: options.reasoning_effort,
            service_tier: options.service_tier,
            context_window: options.context_window,
            agent_preset: options.agent_preset,
            computer_use_enabled: options.computer_use_enabled,
            provider_cursor: options
                .provider_cursor
                .map(serde_json::to_value)
                .transpose()?,
        },
    };
    let supports_steer = match client.request(session_id, runtime_id, command) {
        Ok(launcher_client::ResponsePayload::Started { supports_steer }) => supports_steer,
        Ok(_) => anyhow::bail!("launcher-daemon returned an invalid start response"),
        Err(error) => return Err(error),
    };
    let handle = connect_remote(
        daemon,
        client,
        session_id,
        runtime_id,
        supports_steer,
        None,
        events,
    )?;
    Ok((runtime_id, handle))
}

pub(crate) fn attach_remote(
    daemon: launcher_client::DaemonSupervisor,
    client: launcher_client::DaemonClient,
    session_id: uuid::Uuid,
    runtime_id: uuid::Uuid,
    supports_steer: bool,
    replay_cursor: Option<RuntimeEventCursor>,
    events: DriverEventSender,
) -> anyhow::Result<DriverHandle> {
    connect_remote(
        daemon,
        client,
        session_id,
        runtime_id,
        supports_steer,
        replay_cursor,
        events,
    )
}

fn connect_remote(
    daemon: launcher_client::DaemonSupervisor,
    initial_client: launcher_client::DaemonClient,
    session_id: uuid::Uuid,
    runtime_id: uuid::Uuid,
    supports_steer: bool,
    replay_cursor: Option<RuntimeEventCursor>,
    events: DriverEventSender,
) -> anyhow::Result<DriverHandle> {
    let client_updates = daemon.subscribe_clients();
    let forwarding_daemon = daemon.clone();
    let active_client = Arc::new(Mutex::new(initial_client.clone()));
    let forwarding_client = active_client.clone();
    let closed = Arc::new(AtomicBool::new(false));
    let forwarding_closed = closed.clone();
    let (shutdown, forwarding_shutdown) = bounded(1);
    let forwarding_events = events.clone();
    let thread_initial_client = initial_client.clone();
    let spawn = std::thread::Builder::new()
        .name(format!("launcher-daemon-session-{session_id}"))
        .spawn(move || {
            let mut client = thread_initial_client;
            let mut replay_cursor = replay_cursor;
            let mut remote_events = client.subscribe(session_id, runtime_id);
            loop {
                let disconnected = loop {
                    select! {
                        recv(forwarding_shutdown) -> _ => return,
                        recv(remote_events) -> sequenced => {
                            let Ok(sequenced) = sequenced else {
                                break true;
                            };
                            if replay_cursor.is_some_and(|cursor| {
                                cursor.runtime_id == sequenced.runtime_id
                                    && cursor.epoch == sequenced.epoch
                                    && cursor.sequence >= sequenced.sequence
                            }) {
                                continue;
                            }
                            let cursor = RuntimeEventCursor {
                                runtime_id: sequenced.runtime_id,
                                epoch: sequenced.epoch,
                                sequence: sequenced.sequence,
                            };
                            let event = match launcher_client::event_from_wire(sequenced.event) {
                                Ok(event) => event,
                                Err(error) => DriverEvent::Error(format!(
                                    "launcher-daemon sent an invalid event: {error}"
                                )),
                            };
                            let process_exited = matches!(&event, DriverEvent::ProcessExited);
                            if forwarding_events.send(event).is_err()
                                || forwarding_events
                                    .send(DriverEvent::RuntimeEventCursorAdvanced(cursor))
                                    .is_err()
                            {
                                return;
                            }
                            replay_cursor = Some(cursor);
                            if process_exited {
                                break false;
                            }
                        }
                    }
                };
                client.unsubscribe(session_id, runtime_id);
                if !disconnected || forwarding_closed.load(Ordering::Acquire) {
                    break;
                }

                // A closed WebSocket says nothing about the provider process.
                // Wait for the supervisor's next connection, then ask that
                // daemon whether this exact runtime survived before changing
                // the task status.
                let replacement = loop {
                    select! {
                        recv(forwarding_shutdown) -> _ => return,
                        recv(client_updates) -> replacement => {
                            let Ok(replacement) = replacement else {
                                return;
                            };
                            if !client.same_connection(&replacement) {
                                break replacement;
                            }
                        }
                    }
                };
                let attached = replacement.request(
                    session_id,
                    uuid::Uuid::nil(),
                    launcher_client::Command::AttachSession,
                );
                match attached {
                    Ok(launcher_client::ResponsePayload::SessionRuntime {
                        runtime_id: Some(attached_runtime_id),
                        ..
                    }) if attached_runtime_id == runtime_id => {}
                    Ok(launcher_client::ResponsePayload::SessionRuntime { .. }) => {
                        let _ = forwarding_events.send(DriverEvent::ProcessExited);
                        break;
                    }
                    Err(_) if replacement.is_disconnected() => {
                        // This replacement also disappeared. Its client
                        // channel will be followed by another supervisor
                        // publication; keep the task live until one can answer
                        // authoritatively.
                        client = replacement;
                        continue;
                    }
                    unexpected => {
                        // A protocol error or a full queue need not close the
                        // socket. Waiting for another replacement would strand
                        // this task. Keep its exact generation's event route
                        // and request reconciliation without ending the turn.
                        let reason = unexpected.err().map_or_else(
                            || "invalid runtime attachment response".into(),
                            |error| error.to_string(),
                        );
                        forwarding_daemon
                            .report_command_error(session_id, format!("attachSession: {reason}"));
                    }
                }
                *forwarding_client.lock() = replacement.clone();
                client = replacement;
                remote_events = client.subscribe(session_id, runtime_id);
            }
        });
    if let Err(error) = spawn {
        initial_client.unsubscribe(session_id, runtime_id);
        return Err(error.into());
    }
    Ok(DriverHandle::from_control(Arc::new(RemoteDriverControl {
        daemon,
        client: active_client,
        session_id,
        runtime_id,
        supports_steer,
        events,
        closed,
        shutdown,
    })))
}

struct RemoteDriverControl {
    daemon: launcher_client::DaemonSupervisor,
    client: Arc<Mutex<launcher_client::DaemonClient>>,
    session_id: uuid::Uuid,
    runtime_id: uuid::Uuid,
    supports_steer: bool,
    events: DriverEventSender,
    closed: Arc<AtomicBool>,
    shutdown: Sender<()>,
}

impl RemoteDriverControl {
    fn request(&self, command: launcher_client::Command) {
        let client = self.client.lock().clone();
        let session = self.session_id;
        let operation = command.operation_name();
        // Enqueue before spawning: a fast Cancel cannot overtake its Prompt.
        let reply = client.request_control(session, self.runtime_id, command);
        let daemon = self.daemon.clone();
        smol::spawn(async move {
            let result = match reply {
                Ok(reply) => reply.await,
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                // A concurrent client may already own the turn. Report the
                // command failure separately, then rehydrate authoritative
                // state. Never synthesize a provider error or turn end.
                daemon.report_command_error(session, format!("{operation}: {error}"));
            }
        })
        .detach();
    }
}

impl DriverControl for RemoteDriverControl {
    fn prompt(&self, prompt: String, turn_id: Option<uuid::Uuid>, message_id: Option<uuid::Uuid>) {
        self.request(launcher_client::Command::Prompt {
            prompt,
            turn_id,
            message_id,
        });
    }

    fn supports_steer(&self) -> bool {
        self.supports_steer
    }

    fn steer(&self, prompt: String) {
        self.request(launcher_client::Command::Steer { prompt });
    }

    fn cancel(&self) {
        self.request(launcher_client::Command::Cancel);
    }

    fn cancel_computer_use(&self) {
        self.request(launcher_client::Command::CancelComputerUse);
    }

    fn refresh_background_work(&self) {
        self.request(launcher_client::Command::RefreshBackgroundWork);
    }

    fn stop_background_work(&self, key: BackgroundWorkKey, control_id: String) {
        match serde_json::to_value(key) {
            Ok(key) => {
                self.request(launcher_client::Command::StopBackgroundWork { key, control_id })
            }
            Err(error) => {
                let _ = self.events.send(DriverEvent::Error(format!(
                    "could not encode background-work command: {error}"
                )));
            }
        }
    }

    fn respond(&self, request_id: String, option_id: String) {
        self.request(launcher_client::Command::Respond {
            request_id,
            option_id,
        });
    }

    fn respond_user_input(
        &self,
        request_id: String,
        answers: Vec<launcher_protocol::model::UserInputAnswer>,
    ) {
        self.request(launcher_client::Command::RespondUserInput {
            request_id,
            answers,
        });
    }

    fn goal(&self, operation: launcher_protocol::model::GoalOperation) {
        self.request(launcher_client::Command::Goal { operation });
    }

    fn rename(&self, title: String) {
        self.request(launcher_client::Command::RenameSession { title });
    }

    fn run_computer_tool(&self, request: ComputerToolRequest) {
        self.request(launcher_client::Command::RunComputerTool {
            request: launcher_client::WireComputerToolRequest {
                call_id: request.call_id,
                tool: request.tool,
                arguments: request.arguments,
            },
        });
    }

    fn reject_computer_tool(&self, request: ComputerToolRequest, reason: String) {
        self.request(launcher_client::Command::RejectComputerTool {
            request: launcher_client::WireComputerToolRequest {
                call_id: request.call_id,
                tool: request.tool,
                arguments: request.arguments,
            },
            reason,
        });
    }

    fn apply_options(&self, options: SessionOptions) -> bool {
        let options = (|| {
            Ok::<_, anyhow::Error>(launcher_client::WireSessionOptions {
                mode: launcher_client::encode_enum(options.mode)?,
                model: options.model,
                reasoning_effort: options.reasoning_effort,
                service_tier: options.service_tier,
                context_window: options.context_window,
            })
        })();
        let Ok(options) = options else {
            return false;
        };
        let client = self.client.lock().clone();
        matches!(
            client.request(
                self.session_id,
                self.runtime_id,
                launcher_client::Command::ApplyOptions { options }
            ),
            Ok(launcher_client::ResponsePayload::OptionsApplied { applied: true })
        )
    }

    fn rollback(&self, turns: usize) -> anyhow::Result<Option<ProviderResumeCursor>> {
        let client = self.client.lock().clone();
        match client.request(
            self.session_id,
            self.runtime_id,
            launcher_client::Command::Rollback { turns },
        )? {
            launcher_client::ResponsePayload::Cursor { cursor } => cursor
                .map(serde_json::from_value)
                .transpose()
                .map_err(Into::into),
            _ => anyhow::bail!("launcher-daemon returned an invalid rollback response"),
        }
    }

    fn fork(&self, turns_to_remove: usize) -> anyhow::Result<ProviderResumeCursor> {
        let client = self.client.lock().clone();
        match client.request(
            self.session_id,
            self.runtime_id,
            launcher_client::Command::Fork { turns_to_remove },
        )? {
            launcher_client::ResponsePayload::Cursor {
                cursor: Some(cursor),
            } => serde_json::from_value(cursor).map_err(Into::into),
            _ => anyhow::bail!("launcher-daemon returned an invalid fork response"),
        }
    }

    fn close(&self) {
        self.request(launcher_client::Command::CloseSession);
    }
}

impl Drop for RemoteDriverControl {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.shutdown.try_send(());
        let client = self.client.lock().clone();
        client.unsubscribe(self.session_id, self.runtime_id);
    }
}
