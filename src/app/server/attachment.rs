//! Runtime discovery is bound to the socket which supplied the catalog.
use super::catalog::restored_challenges;
use super::*;

pub(in crate::app) struct Attachment {
    daemon: DaemonSupervisor,
    source: Connection,
    session_id: Uuid,
    wake: smol::channel::Sender<()>,
}

impl ServerContext {
    pub(in crate::app) fn install_attachment(
        &mut self,
        index: usize,
        session: AgentSession,
        prepared: PreparedDriver,
        started: Instant,
    ) {
        let id = session.id;
        if self.store.may_replace_session(&self.state, id, started) {
            self.state.sessions[index] = session;
        }
        self.install_prepared_driver(id, prepared);
        if let Some(runtime) = self.runtimes.get_mut(&id) {
            runtime.stream_phase = restored_stream_phase(&self.state.sessions[index]);
        }
    }

    pub(in crate::app) fn begin_attachment(
        &mut self,
        session_id: Uuid,
    ) -> Option<(Uuid, Attachment)> {
        if self.runtimes.contains_key(&session_id)
            || self.promptless_runtime_starts.contains(&session_id)
            || self.runtime_attach_pending.contains_key(&session_id)
        {
            return None;
        }
        let request = Uuid::new_v4();
        self.runtime_attach_pending.insert(session_id, request);
        Some((
            request,
            Attachment {
                daemon: self.daemon.clone(),
                source: self.connection(),
                session_id,
                wake: self.event_wake_tx.clone(),
            },
        ))
    }
}

impl Attachment {
    pub(in crate::app) async fn run(
        self,
    ) -> (
        Connection,
        anyhow::Result<Option<(AgentSession, PreparedDriver)>>,
    ) {
        // Either read can be refused during a burst of attachments. A
        // refusal never counts as evidence that a session is orphaned.
        let attempt = || {
            attach_driver(
                self.daemon.clone(),
                self.source.client.clone(),
                self.session_id,
                self.wake.clone(),
            )
        };
        for delay in [250, 1000, 2000] {
            let result = attempt();
            if !matches!(&result, Err(error) if error.to_string() == launcher_protocol::REQUEST_QUEUE_FULL)
            {
                return (self.source, result);
            }
            smol::Timer::after(Duration::from_millis(delay)).await;
        }
        let result = attempt();
        (self.source, result)
    }
}

fn attach_driver(
    daemon: launcher_client::DaemonSupervisor,
    client: DaemonClient,
    session_id: Uuid,
    event_wake: smol::channel::Sender<()>,
) -> anyhow::Result<Option<(AgentSession, PreparedDriver)>> {
    let Some(mut session) =
        launcher_client::persistence::hydrate_session_from(&client, session_id)?
    else {
        return Ok(None);
    };
    let response = client.request(
        session_id,
        Uuid::nil(),
        launcher_client::Command::AttachSession,
    )?;
    let launcher_client::ResponsePayload::SessionRuntime {
        runtime_id,
        supports_steer,
        pending_challenges,
        subagents,
    } = response
    else {
        anyhow::bail!("launcher-daemon returned an invalid runtime attachment response");
    };
    let Some(runtime_id) = runtime_id else {
        return Ok(None);
    };
    if client
        .daemon_info()
        .capabilities
        .iter()
        .any(|cap| cap == "daemonRuntime")
        && let launcher_client::ResponsePayload::RuntimeOptions {
            options,
            restart_required: false,
            ..
        } = client.request(
            session_id,
            runtime_id,
            launcher_client::Command::ReadRuntimeOptions,
        )?
    {
        session.runtime_mode = launcher_client::decode_enum(&options.mode)?;
        session.model = options.model;
        session.reasoning_effort = options.reasoning_effort;
        session.service_tier = options.service_tier;
        session.context_window = options.context_window;
    }
    let (event_tx, events) = driver::event_channel(event_wake);
    for challenge in restored_challenges(&mut session, runtime_id, pending_challenges) {
        let _ = event_tx.send(challenge);
    }
    let handle = driver::attach_remote(
        daemon,
        client,
        session_id,
        runtime_id,
        supports_steer,
        driver::ReplayState::new(session.runtime_event_cursor, subagents),
        event_tx,
    )?;
    Ok(Some((
        session,
        PreparedDriver {
            runtime_id,
            handle,
            events,
        },
    )))
}
