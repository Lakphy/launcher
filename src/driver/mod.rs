//! Desktop proxy for the provider runtime owned by `launcher-daemon`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::model::{
    BackgroundWorkEvent, BackgroundWorkItem, BackgroundWorkKey, BackgroundWorkKind, DriverEvent,
    ProviderKind, ProviderResumeCursor, RuntimeEventCursor,
};
use crossbeam_channel::{Sender, bounded, select};
use parking_lot::Mutex;

pub use launcher_client::driver::{
    DriverControl, DriverEventSender, DriverHandle, DriverStartOptions, SessionOptions,
    event_channel,
};

pub(crate) fn start_remote(
    daemon: launcher_client::DaemonSupervisor,
    client: launcher_client::DaemonClient,
    session_id: uuid::Uuid,
    project_id: uuid::Uuid,
    expected_runtime_id: Option<uuid::Uuid>,
    provider: ProviderKind,
    options: DriverStartOptions,
    events: DriverEventSender,
) -> anyhow::Result<(uuid::Uuid, DriverHandle)> {
    let runtime_id = uuid::Uuid::new_v4();
    let managed = client
        .daemon_info()
        .capabilities
        .iter()
        .any(|cap| cap == "daemonRuntime");
    let options = launcher_client::WireDriverStartOptions {
        provider: launcher_client::encode_enum(provider)?,
        binary: options.binary,
        cwd: options.cwd,
        mode: launcher_client::encode_enum(options.mode)?,
        model: options.model,
        reasoning_effort: options.reasoning_effort,
        service_tier: options.service_tier,
        context_window: options.context_window,
        agent_preset: options.agent_preset,
        computer_use_enabled: options.computer_use_enabled && client.computer_authorized(),
        provider_cursor: options
            .provider_cursor
            .map(serde_json::to_value)
            .transpose()?,
    };
    let command = if managed {
        launcher_client::Command::StartTask {
            project_id,
            expected_runtime_id,
            options,
        }
    } else {
        launcher_client::Command::Start { options }
    };
    let (runtime_id, supports_steer) = match client.request(session_id, runtime_id, command) {
        Ok(launcher_client::ResponsePayload::Started { supports_steer }) => {
            (runtime_id, supports_steer)
        }
        Ok(launcher_client::ResponsePayload::SessionRuntime {
            runtime_id: Some(active),
            supports_steer,
            ..
        }) => (active, supports_steer),
        Ok(_) => anyhow::bail!("launcher-daemon returned an invalid start response"),
        Err(error) => return Err(error),
    };
    let handle = connect_remote(
        daemon,
        client,
        session_id,
        runtime_id,
        supports_steer,
        ReplayState::default(),
        events,
    )?;
    Ok((runtime_id, handle))
}

#[derive(Default)]
pub(crate) struct ReplayState {
    transcript: Option<RuntimeEventCursor>,
    subagents: Option<Vec<launcher_client::SequencedEvent>>,
}

impl ReplayState {
    pub(crate) fn new(
        transcript: Option<RuntimeEventCursor>,
        subagents: Option<Vec<launcher_client::SequencedEvent>>,
    ) -> Self {
        Self {
            transcript,
            subagents,
        }
    }
}

struct ChildReplay {
    watermark: Option<RuntimeEventCursor>,
    pending: Option<Vec<BackgroundWorkItem>>,
}

impl ChildReplay {
    fn new(
        session_id: uuid::Uuid,
        runtime_id: uuid::Uuid,
        frames: Option<Vec<launcher_client::SequencedEvent>>,
    ) -> Self {
        let mut watermark = None;
        let pending = frames.map(|frames| {
            frames
                .into_iter()
                .filter_map(|frame| {
                    if frame.session_id != session_id || frame.runtime_id != runtime_id {
                        return None;
                    }
                    let DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(item)) =
                        launcher_client::event_from_wire(frame.event).ok()?
                    else {
                        return None;
                    };
                    if item.key.kind != BackgroundWorkKind::Subagent {
                        return None;
                    }
                    watermark = Some(RuntimeEventCursor {
                        runtime_id,
                        epoch: frame.epoch,
                        sequence: frame.sequence,
                    });
                    Some(item)
                })
                .collect()
        });
        Self { watermark, pending }
    }

    // subscribe() drains the socket backlog before returning. Install the
    // snapshot after earlier lifecycle events (especially TurnFinished), but
    // before the first live update. An empty queue can also mean a replay gap.
    fn flush(&mut self, events: &DriverEventSender) {
        if let Some(items) = self.pending.take() {
            let _ = events.send(DriverEvent::RestoreSubagents(items));
        }
    }

    fn filter(
        &mut self,
        event: &mut DriverEvent,
        cursor: RuntimeEventCursor,
        events: &DriverEventSender,
    ) -> bool {
        if !self.watermark.is_some_and(|mark| {
            mark.runtime_id == cursor.runtime_id
                && mark.epoch == cursor.epoch
                && mark.sequence >= cursor.sequence
        }) {
            self.flush(events);
            return false;
        }
        match event {
            DriverEvent::BackgroundWork(work) => match work {
                BackgroundWorkEvent::OutputDelta { key, .. }
                | BackgroundWorkEvent::StopRequested(key)
                | BackgroundWorkEvent::StopFailed { key, .. } => {
                    key.kind == BackgroundWorkKind::Subagent
                }
                BackgroundWorkEvent::Upsert(item) => item.key.kind == BackgroundWorkKind::Subagent,
                BackgroundWorkEvent::ReconcileLive { items } => {
                    // Preserve process snapshots without marking the freshly
                    // restored agents lost during the replay window.
                    items.retain(|i| i.key.kind != BackgroundWorkKind::Subagent);
                    *work = BackgroundWorkEvent::ReconcileProcesses {
                        items: std::mem::take(items),
                    };
                    false
                }
                BackgroundWorkEvent::ReconcileProcesses { .. } => false,
            },
            _ => false,
        }
    }
}

pub(crate) fn attach_remote(
    daemon: launcher_client::DaemonSupervisor,
    client: launcher_client::DaemonClient,
    session_id: uuid::Uuid,
    runtime_id: uuid::Uuid,
    supports_steer: bool,
    replay: ReplayState,
    events: DriverEventSender,
) -> anyhow::Result<DriverHandle> {
    connect_remote(
        daemon,
        client,
        session_id,
        runtime_id,
        supports_steer,
        replay,
        events,
    )
}

fn connect_remote(
    daemon: launcher_client::DaemonSupervisor,
    initial_client: launcher_client::DaemonClient,
    session_id: uuid::Uuid,
    runtime_id: uuid::Uuid,
    supports_steer: bool,
    replay: ReplayState,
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
            let mut replay_cursor = replay.transcript;
            let mut children = ChildReplay::new(session_id, runtime_id, replay.subagents);
            let mut route = client.subscribe_runtime(session_id, runtime_id);
            loop {
                let remote_events = route.events();
                if client.computer_authorized() {
                    let _ = client.notify(session_id, runtime_id, launcher_client::Command::WatchComputerUse { watching: true });
                }
                let disconnected = loop {
                    if children.pending.is_some() && remote_events.is_empty() {
                        children.flush(&forwarding_events);
                    }
                    select! {
                        recv(forwarding_shutdown) -> _ => return,
                        recv(remote_events) -> sequenced => {
                            let Ok(sequenced) = sequenced else {
                                break true;
                            };
                            if sequenced.event.kind == "promptSubmitted" && client.computer_authorized() {
                                let _ = client.notify(session_id, runtime_id, launcher_client::Command::WatchComputerUse { watching: true });
                            }
                            if sequenced.sequence == 0 && sequenced.event.kind == "computerUseUpdated" {
                                if let Ok(event) = launcher_client::event_from_wire(sequenced.event) {
                                    let _ = forwarding_events.send(event);
                                }
                                continue;
                            }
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
                            let mut wire = sequenced.event;
                            let instance = wire.provider_instance_id.take();
                            let mut event = match launcher_client::event_from_wire(wire) {
                                Ok(event) => event,
                                Err(error) => DriverEvent::Error(format!(
                                    "launcher-daemon sent an invalid event: {error}"
                                )),
                            };
                            if matches!(&event, DriverEvent::Connected { .. })
                                && let Some(instance) = instance
                                && forwarding_events.send(DriverEvent::ProviderInstanceBound(instance.into())).is_err()
                            {
                                return;
                            }
                            let process_exited = matches!(&event, DriverEvent::ProcessExited);
                            let covered = children.filter(&mut event, cursor, &forwarding_events);
                            if (!covered && forwarding_events.send(event).is_err())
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
                        subagents,
                        ..
                    }) if attached_runtime_id == runtime_id => {
                        children = ChildReplay::new(session_id, runtime_id, subagents);
                    }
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
                route = client.subscribe_runtime(session_id, runtime_id);
            }
        });
    spawn?;
    let authoritative_stream = active_client
        .lock()
        .daemon_info()
        .capabilities
        .iter()
        .any(|cap| cap == "providerReceipts");
    let daemon_runtime = active_client
        .lock()
        .daemon_info()
        .capabilities
        .iter()
        .any(|cap| cap == "daemonRuntime");
    Ok(DriverHandle::from_control(Arc::new(RemoteDriverControl {
        authoritative_stream,
        daemon_runtime,
        revision: AtomicU64::new(0),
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
    authoritative_stream: bool,
    daemon_runtime: bool,
    revision: AtomicU64,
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
        self.request_control(command, None);
    }

    fn request_control(
        &self,
        command: launcher_client::Command,
        stop: Option<(BackgroundWorkKey, String)>,
    ) {
        let client = self.client.lock().clone();
        let session = self.session_id;
        let operation = command.operation_name();
        // Enqueue before spawning: a fast Cancel cannot overtake its Prompt.
        let reply = client.request_control(session, self.runtime_id, command);
        let daemon = self.daemon.clone();
        let stop = stop.map(|(key, id)| (self.events.clone(), key, id));
        smol::spawn(async move {
            let result = match reply {
                Ok(reply) => reply.await,
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                // The panel optimistically marked this target as stopping.
                // A refused RPC produces no provider event to undo that.
                if let Some((events, key, control_id)) = stop {
                    let _ = events.send(DriverEvent::BackgroundWork(
                        BackgroundWorkEvent::StopFailed {
                            key,
                            control_id: Some(control_id),
                            message: error.to_string(),
                        },
                    ));
                }
                // A concurrent client may already own the turn. Report the
                // command failure separately, then rehydrate authoritative
                // state. Never synthesize a provider error or turn end.
                daemon.report_command_error(session, format!("{operation}: {error}"));
            }
        })
        .detach();
    }
}

fn steer_command(
    authoritative: bool,
    revision: u64,
    turn_id: Option<uuid::Uuid>,
    submission: launcher_client::model::QueuedMessage,
    options: SessionOptions,
) -> launcher_client::Command {
    launcher_client::Command::Steer {
        prompt: submission.content.clone(),
        turn_id,
        submission: authoritative.then(|| Box::new(submission)),
        context: authoritative.then(|| {
            Box::new(launcher_client::TurnContext {
                revision: (revision > 0).then_some(revision),
                expected: options.into(),
                display_content: None,
                attachments: vec![],
            })
        }),
    }
}

impl DriverControl for RemoteDriverControl {
    fn daemon_runtime(&self) -> bool {
        self.daemon_runtime
    }

    fn stop_computer_use(&self, turn_id: uuid::Uuid) {
        self.request(launcher_client::Command::StopComputerUse { turn_id });
    }

    fn cancel_turn(&self, turn_id: uuid::Uuid) {
        self.request(launcher_client::Command::CancelTurn { turn_id });
    }

    fn authoritative_stream(&self) -> bool {
        self.authoritative_stream
    }
    fn prompt(
        &self,
        prompt: String,
        turn_id: Option<uuid::Uuid>,
        message_id: Option<uuid::Uuid>,
        mut context: launcher_client::TurnContext,
    ) -> anyhow::Result<launcher_client::driver::ControlReply> {
        let revision = self.revision.load(Ordering::Acquire);
        context.revision = (revision > 0).then_some(revision);
        let command = launcher_client::Command::Prompt {
            context: self.authoritative_stream.then(|| Box::new(context)),
            prompt,
            turn_id,
            message_id,
        };
        let client = self.client.lock().clone();
        Ok(Box::pin(client.request_control(
            self.session_id,
            self.runtime_id,
            command,
        )?))
    }

    fn supports_steer(&self) -> bool {
        self.supports_steer
    }

    fn steer(
        &self,
        turn_id: Option<uuid::Uuid>,
        submission: launcher_client::model::QueuedMessage,
        options: SessionOptions,
    ) -> anyhow::Result<launcher_client::driver::SteerReply> {
        let command = steer_command(
            self.authoritative_stream,
            self.revision.load(Ordering::Acquire),
            turn_id,
            submission,
            options,
        );
        let client = self.client.lock().clone();
        let reply = client.request_control(self.session_id, self.runtime_id, command)?;
        Ok(Box::pin(reply))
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
        match serde_json::to_value(&key) {
            Ok(encoded) => self.request_control(
                launcher_client::Command::StopBackgroundWork {
                    key: encoded,
                    control_id: control_id.clone(),
                },
                Some((key, control_id)),
            ),
            Err(error) => {
                let _ = self.events.send(DriverEvent::BackgroundWork(
                    BackgroundWorkEvent::StopFailed {
                        key,
                        control_id: Some(control_id),
                        message: format!("could not encode background-work command: {error}"),
                    },
                ));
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

    fn apply_options(&self, options: SessionOptions) -> bool {
        let options = options.into();
        let client = self.client.lock().clone();
        match client.request(
            self.session_id,
            self.runtime_id,
            launcher_client::Command::ApplyOptions { options },
        ) {
            Ok(launcher_client::ResponsePayload::OptionsApplied {
                applied, revision, ..
            }) => {
                self.revision.store(revision, Ordering::Release);
                applied
            }
            Err(error) => {
                self.daemon
                    .report_command_error(self.session_id, format!("applyOptions: {error}"));
                false
            }
            _ => false,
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::BackgroundWorkStatus;
    use uuid::Uuid;

    #[test]
    fn steer_sends_effective_settings_and_identity_only_to_authoritative_daemons() {
        let turn = Uuid::new_v4();
        let submission = launcher_client::model::QueuedMessage::with_presentation(
            "expanded",
            Some("/skill".into()),
            vec![],
        );
        let options = SessionOptions {
            mode: crate::model::RuntimeMode::Ask,
            model: Some("model".into()),
            reasoning_effort: Some("high".into()),
            service_tier: Some("fast".into()),
            context_window: Some("1m".into()),
        };
        for (authoritative, revision) in [(false, 4), (true, 0), (true, 4)] {
            let launcher_client::Command::Steer {
                prompt,
                turn_id,
                submission: wire,
                context,
            } = steer_command(
                authoritative,
                revision,
                Some(turn),
                submission.clone(),
                options.clone(),
            )
            else {
                panic!("expected steer command")
            };
            assert_eq!(turn_id, Some(turn));
            assert_eq!(prompt, "expanded");
            assert_eq!(
                wire.as_ref().map(|q| q.id),
                authoritative.then_some(submission.id)
            );
            assert_eq!(context.is_some(), authoritative);
            if let Some(context) = context {
                assert_eq!(context.expected, options.clone().into());
                assert_eq!(context.revision, (revision > 0).then_some(revision));
                assert!(context.display_content.is_none());
                assert!(context.attachments.is_empty());
                assert_eq!(wire.unwrap().display_content.as_deref(), Some("/skill"));
            }
        }
    }

    #[test]
    fn child_snapshot_follows_old_turn_end_and_precedes_live_output() {
        let (tx, rx) = event_channel(smol::channel::bounded(1).0);
        let mark = RuntimeEventCursor {
            runtime_id: Uuid::new_v4(),
            epoch: Uuid::new_v4(),
            sequence: 5,
        };
        let agent = BackgroundWorkItem::new(
            BackgroundWorkKind::Subagent,
            "a",
            "Worker",
            BackgroundWorkStatus::Running,
        );
        let mut replay = ChildReplay {
            watermark: Some(mark),
            pending: Some(vec![agent.clone()]),
        };
        let mut end = DriverEvent::TurnFinished {
            success: true,
            summary: None,
        };
        assert!(!replay.filter(
            &mut end,
            RuntimeEventCursor {
                sequence: 4,
                ..mark
            },
            &tx
        ));
        tx.send(end).unwrap();
        let mut delta = DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta {
            key: agent.key,
            delta: "progress".into(),
        });
        assert!(replay.filter(&mut delta, mark, &tx));
        let mut process =
            DriverEvent::BackgroundWork(BackgroundWorkEvent::ReconcileLive { items: vec![] });
        assert!(!replay.filter(&mut process, mark, &tx));
        assert!(matches!(
            process,
            DriverEvent::BackgroundWork(BackgroundWorkEvent::ReconcileProcesses { .. })
        ));
        assert!(!replay.filter(
            &mut delta,
            RuntimeEventCursor {
                sequence: 6,
                ..mark
            },
            &tx
        ));
        tx.send(delta.clone()).unwrap();
        assert!(!replay.filter(
            &mut delta,
            RuntimeEventCursor {
                epoch: Uuid::new_v4(),
                ..mark
            },
            &tx
        ));
        replay.flush(&tx);
        assert!(
            matches!(rx.try_iter().collect::<Vec<_>>().as_slice(), [DriverEvent::TurnFinished{..},DriverEvent::RestoreSubagents(items),DriverEvent::BackgroundWork(_)] if items.len()==1)
        );
    }
}
