//! A per-session gate orders provider frames with commands and client saves.
//! No socket subscription owns a session. Workers hold a Weak between events
//! so the provider channel cannot create a cycle with the owning backend.
use super::*;
use crate::model::{BackgroundWorkEvent, BackgroundWorkKey, MessageRole, Project};
use crate::model::{SteerOutcome, SteerReceipt};
use crate::persistence::journal::{Change, Operation};
use crate::persistence::tool_outputs::{self, ToolOutput};
use launcher_protocol::SequencedEvent;
use parking_lot::{RwLock, RwLockUpgradableReadGuard};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(300);

struct Seed {
    cwd: PathBuf,
    workspace_identity: Option<runtime_start::WorkspaceIdentity>,
    computer_use: bool,
    session: AgentSession,
    queue_changed: crossbeam_channel::Sender<()>,
    completed_turn: Option<Uuid>,
    last_active: Instant,
    observers: HashSet<u64>,
    // An autonomous turn can follow a submitted one on the same driver.
    // Retain the cold/warm distinction, never the settled prompt's ID.
    has_dispatched: bool,
    submitted: Option<(Uuid, Instant)>,
    reported_quiet: bool,
    pending_steers: Vec<SteerReceipt>,
    steer_ids: HashSet<Uuid>,
    legacy_steers: Vec<String>,
    options_stale: bool,
    revision: u64,
}

impl Seed {
    // Waiting for a user, detached tool or provider can all be legitimate.
    // Sample once per prompt on the existing maintenance tick.
    fn quiet_event(&mut self, runtime: Uuid, now: Instant) -> Option<launcher_diagnostics::Event> {
        let (turn, started) = self.submitted?;
        let idle = now.saturating_duration_since(self.last_active);
        if self.reported_quiet || idle < MAINTENANCE_INTERVAL {
            return None;
        }
        self.reported_quiet = true;
        let mut event =
            launcher_diagnostics::Event::scoped("provider.turn_quiet", self.session.id, runtime);
        event.turn = Some(turn);
        event.provider = Some(self.session.provider.id());
        event.wait_ms = Some(idle.as_millis() as u64);
        event.elapsed_ms = Some(now.saturating_duration_since(started).as_millis() as u64);
        Some(event)
    }

    fn validate_context(
        &self,
        context: Option<&launcher_protocol::TurnContext>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.options_stale,
            "provider settings require a runtime restart"
        );
        if let Some(context) = context {
            anyhow::ensure!(
                context.revision.is_none_or(|r| r == self.revision),
                "settings revision changed, refresh before sending"
            );
            let expected = &context.expected;
            let live = &self.session;
            anyhow::ensure!(
                live.runtime_mode == decode_enum(&expected.mode)?
                    && live.model == expected.model
                    && live.reasoning_effort == expected.reasoning_effort
                    && live.service_tier == expected.service_tier
                    && live.context_window == expected.context_window,
                "runtime settings changed, refresh before sending"
            );
        }
        Ok(())
    }
}

type Challenges = HashMap<(bool, String), SequencedEvent>;

pub(super) struct Authority {
    settings: Arc<DaemonSettingsStore>,
    pub sessions: Mutex<HashMap<Uuid, (Uuid, DriverHandle)>>,
    pub task_store: StateStore,
    pub task_state: Mutex<PersistedState>,
    pub removed_session_ids: Mutex<HashSet<Uuid>>,
    gates: Mutex<HashMap<Uuid, Weak<RwLock<()>>>>,
    seeds: Mutex<HashMap<Uuid, Seed>>,
    background: Mutex<HashMap<Uuid, subagents::BackgroundState>>,
    stalled: Mutex<HashMap<Uuid, Uuid>>,
    cancelling: Mutex<HashSet<Uuid>>,
    challenges: Mutex<HashMap<Uuid, Challenges>>,
    writing: AtomicUsize,
}

struct Pending<'a>(&'a AtomicUsize);
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

// Drain the frames already in the provider channel when a late save woke
// us. An exit or autonomous turn start takes precedence over a new prompt.
// Bound the wait by that initial backlog, even on a busy background stream.
fn before_queue_wake(
    receiver: &crossbeam_channel::Receiver<DriverEvent>,
    remaining: &mut Option<usize>,
) -> (Option<DriverEvent>, bool) {
    let event = match receiver.try_recv() {
        Ok(event) => Some(event),
        Err(crossbeam_channel::TryRecvError::Disconnected) => Some(DriverEvent::ProcessExited),
        Err(crossbeam_channel::TryRecvError::Empty) => None,
    };
    let ready = event.is_none() || *remaining == Some(0);
    *remaining = if ready {
        None
    } else {
        remaining.map(|n| n - 1)
    };
    (event, ready)
}

fn batch_child_output(
    receiver: &crossbeam_channel::Receiver<DriverEvent>,
    batch: &mut Vec<DriverEvent>,
    deadline: Instant,
) {
    use crate::model::BackgroundWorkKind;
    let Some(DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta { key, delta })) =
        batch.last()
    else {
        return;
    };
    if key.kind != BackgroundWorkKind::Subagent {
        return;
    }
    let mut bytes = delta.len();
    while bytes < 128 * 1024 && batch.len() < 256 && Instant::now() < deadline {
        let Ok(next) = receiver.recv_deadline(deadline) else {
            break;
        };
        let DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta { key, delta }) = &next
        else {
            batch.push(next);
            break;
        };
        if key.kind != BackgroundWorkKind::Subagent {
            batch.push(next);
            break;
        }
        bytes += delta.len();
        if let Some(DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta {
            key: previous,
            delta: text,
        })) = batch.last_mut()
            && previous == key
        {
            text.push_str(delta);
        } else {
            batch.push(next);
        }
    }
}

impl Authority {
    pub fn new(
        store: StateStore,
        mut state: PersistedState,
        removed: HashSet<Uuid>,
        settings: Arc<DaemonSettingsStore>,
    ) -> anyhow::Result<Self> {
        // A provider may have acted before a process died. Settle the display
        // without dispatching anything, and keep the operation for review.
        for id in store.recover_operations()? {
            if let Some(session) = state.sessions.iter().find(|s| s.id == id) {
                let mut session = session.clone();
                store.hydrate(&mut session)?;
                let mut recovery = launcher_diagnostics::Event::scoped(
                    "provider.operation_recovered",
                    id,
                    Uuid::nil(),
                );
                recovery.turn = session.active_turn_id();
                recovery.provider = Some(session.provider.id());
                reducer::interrupt(&mut session);
                let projects = state.projects.clone();
                store.update_with_change(
                    &mut state,
                    projects,
                    vec![session],
                    None,
                    Some(&Change {
                        session_id: id,
                        expected: None,
                        payload: "{}",
                        kind: "interrupted",
                        operation: None,
                        terminal: false,
                    }),
                )?;
                recovery.warn();
            }
        }
        Ok(Self {
            settings,
            task_store: store,
            task_state: Mutex::new(state),
            removed_session_ids: Mutex::new(removed),
            sessions: Mutex::default(),
            gates: Mutex::default(),
            seeds: Mutex::default(),
            background: Mutex::default(),
            stalled: Mutex::default(),
            cancelling: Mutex::default(),
            challenges: Mutex::default(),
            writing: AtomicUsize::default(),
        })
    }

    fn gate(&self, id: Uuid) -> Arc<RwLock<()>> {
        let mut gates = self.gates.lock();
        if let Some(existing) = gates.get(&id).and_then(Weak::upgrade) {
            return existing;
        }
        if gates.len() > 256 {
            gates.retain(|_, gate| gate.strong_count() > 0);
        }
        let gate = Arc::new(RwLock::new(()));
        gates.insert(id, Arc::downgrade(&gate));
        gate
    }

    pub fn with_session_access<T>(&self, request: Request, run: impl FnOnce(Request) -> T) -> T {
        // Reconnection needs the last published runtime and transcript.
        // Other requests (including SessionHead barriers) keep write ordering.
        let snapshot = match &request.command {
            Command::AttachSession => Some(request.session_id),
            Command::HydrateSession { session_id }
            | Command::ListSubagents { session_id, .. }
            | Command::ReadToolOutput { session_id, .. }
            | Command::ReadSubagentOutput { session_id, .. } => Some(*session_id),
            _ => None,
        };
        if let Some(id) = snapshot {
            let gate = self.gate(id);
            let _read = gate.read();
            return run(request);
        }
        if let Command::SaveTaskState { sessions, .. } = &request.command {
            // Reserve in ID order first. Waiting for another writer in
            // one session must not block readers of the rest of the batch.
            let mut ids = sessions.iter().map(|s| s.id).collect::<Vec<_>>();
            ids.sort_unstable();
            ids.dedup();
            let gates = ids.into_iter().map(|id| self.gate(id)).collect::<Vec<_>>();
            let reservations = gates
                .iter()
                .map(|g| g.upgradable_read())
                .collect::<Vec<_>>();
            let _write = reservations
                .into_iter()
                .map(RwLockUpgradableReadGuard::upgrade)
                .collect::<Vec<_>>();
            return run(request);
        }
        let target = match &request.command {
            Command::Workspace {
                operation: WorkspaceOperation::CreateWorktree { session_id, .. },
            } => *session_id,
            _ => request.session_id,
        };
        let gate = (!target.is_nil()).then(|| self.gate(target));
        let _write = gate.as_ref().map(|g| g.write());
        run(request)
    }

    pub(super) fn set_unread(&self, id: Uuid, turn: Option<Uuid>, sink: &EventSink) {
        match self.settings.set_unread_turn(id, turn) {
            Ok(true) => sink.workspace_flags_changed(),
            Ok(false) => {}
            Err(error) => {
                // A secondary indicator cannot roll back a committed turn or
                // cause a successfully dispatched prompt to be replayed.
                launcher_diagnostics::failure("settings.unread_write_failed", &error.to_string());
            }
        }
    }

    pub fn blockers(&self) -> Vec<(&'static str, usize)> {
        let active = self.sessions.lock().keys().copied().collect::<HashSet<_>>();
        let state = self.task_state.lock();
        let mut busy = 0;
        let mut waiting = 0;
        for session in state.sessions.iter().filter(|s| active.contains(&s.id)) {
            if session.status == SessionStatus::Waiting {
                waiting += 1;
            } else if session.status.is_busy() || session.active_turn_id().is_some() {
                busy += 1;
            }
        }
        drop(state);
        let (review, queued) = self.task_store.operation_blockers().unwrap_or((1, 0));
        let background = self.background.lock().values().map(|b| b.live.len()).sum();
        vec![
            ("activeTurns", busy),
            ("waitingForInput", waiting),
            ("queuedPrompts", queued),
            ("backgroundWork", background),
            (
                "pendingWrites",
                self.writing.load(Ordering::Acquire) + self.stalled.lock().len(),
            ),
            ("needsReview", review),
        ]
    }

    pub fn seed(
        &self,
        id: Uuid,
        provider: ProviderKind,
        options: &DriverStartOptions,
    ) -> crossbeam_channel::Receiver<()> {
        let (queue_changed, wake) = crossbeam_channel::bounded(1);
        let mut session = AgentSession::new(Uuid::nil(), provider);
        session.id = id;
        session.provider_cursor = options.provider_cursor.clone();
        session.provider_instance_id =
            Some(crate::provider_instance::Instance::resolve(provider, &options.binary).id);
        session.model = options.model.clone();
        session.runtime_mode = options.mode;
        session.service_tier = options.service_tier.clone();
        session.reasoning_effort = options.reasoning_effort.clone();
        session.context_window = options.context_window.clone();
        session.agent_preset = options.agent_preset.clone();
        self.seeds.lock().insert(
            id,
            Seed {
                cwd: options.cwd.clone(),
                workspace_identity: None,
                computer_use: options.computer_use_enabled,
                session,
                queue_changed,
                completed_turn: None,
                last_active: Instant::now(),
                observers: HashSet::new(),
                has_dispatched: false,
                submitted: None,
                reported_quiet: false,
                pending_steers: Vec::new(),
                steer_ids: HashSet::new(),
                legacy_steers: Vec::new(),
                options_stale: false,
                revision: 0,
            },
        );
        wake
    }

    pub(super) fn set_workspace(
        &self,
        id: Uuid,
        project_id: Uuid,
        workspace: crate::model::SessionWorkspace,
        identity: runtime_start::WorkspaceIdentity,
    ) {
        if let Some(seed) = self.seeds.lock().get_mut(&id) {
            seed.session.project_id = project_id;
            seed.session.workspace = workspace;
            seed.workspace_identity = Some(identity);
        }
    }

    pub(super) fn validate_workspace(&self, id: Uuid) -> anyhow::Result<()> {
        // The caller holds only this session's gate during the metadata read.
        let Some((cwd, expected)) = self
            .seeds
            .lock()
            .get(&id)
            .and_then(|seed| Some((seed.cwd.clone(), seed.workspace_identity?)))
        else {
            return Ok(()); // Legacy starts have no registered workspace.
        };
        anyhow::ensure!(
            runtime_start::WorkspaceIdentity::read(&cwd)? == expected,
            "the task workspace was replaced; restart the runtime"
        );
        Ok(())
    }

    pub(super) fn check_attachment(
        &self,
        id: Uuid,
        project: Uuid,
        provider: ProviderKind,
        options: &DriverStartOptions,
    ) -> anyhow::Result<()> {
        self.validate_workspace(id)?;
        let seeds = self.seeds.lock();
        let seed = seeds.get(&id).context("runtime changed")?;
        anyhow::ensure!(
            seed.session.provider == provider
                && seed.cwd == options.cwd
                && seed.computer_use == options.computer_use_enabled
                && seed.session.agent_preset == options.agent_preset
                && (seed.session.project_id.is_nil() || seed.session.project_id == project),
            "the running task has a different target"
        );
        Ok(())
    }

    pub(super) fn check_restart(&self, id: Uuid, legacy: bool) -> anyhow::Result<()> {
        // A simultaneous first start may be registered before its first prompt.
        // An old client cannot supply the expected generation to replace it.
        let pending = self.seeds.lock().get(&id).is_some_and(|seed| {
            (legacy && !seed.session.project_id.is_nil())
                || seed.submitted.is_some()
                || !seed.pending_steers.is_empty()
                || !seed.legacy_steers.is_empty()
        });
        let waiting = self.challenges.lock().contains_key(&id);
        let cancelling = self.cancelling.lock().contains(&id);
        let background = self
            .background
            .lock()
            .get(&id)
            .is_some_and(|s| !s.live.is_empty());
        let busy = self.task_state.lock().sessions.iter().any(|s| {
            s.id == id
                && (s.status.is_busy()
                    || s.active_turn_id().is_some()
                    || !s.queued_messages.is_empty())
        });
        anyhow::ensure!(
            !(pending || waiting || cancelling || background || busy),
            "the session has active or pending work; attach instead of restarting"
        );
        Ok(())
    }

    pub(super) fn runtime_options(&self, id: Uuid, rid: Uuid) -> anyhow::Result<ResponsePayload> {
        self.driver(id, rid)
            .context("the session runtime is no longer active")?;
        let seeds = self.seeds.lock();
        let seed = seeds.get(&id).context("missing start options")?;
        let live = &seed.session;
        Ok(ResponsePayload::RuntimeOptions {
            options: launcher_protocol::WireSessionOptions {
                mode: encode_enum(live.runtime_mode)?,
                model: live.model.clone(),
                reasoning_effort: live.reasoning_effort.clone(),
                service_tier: live.service_tier.clone(),
                context_window: live.context_window.clone(),
            },
            revision: seed.revision,
            restart_required: seed.options_stale,
        })
    }

    pub fn wake_queue(&self, id: Uuid, turn_id: Uuid) {
        if let Some(seed) = self.seeds.lock().get(&id)
            && seed.completed_turn == Some(turn_id)
        {
            // The worker re-reads the committed queue under its gate. Multiple
            // saves only need one wakeup, never retain a second prompt copy.
            let _ = seed.queue_changed.try_send(());
        }
    }

    pub(super) fn computer_runtime(&self, id: Uuid) -> bool {
        self.seeds.lock().get(&id).is_some_and(|s| s.computer_use)
    }

    pub(super) fn managed_runtime(&self, id: Uuid) -> bool {
        self.seeds
            .lock()
            .get(&id)
            .is_some_and(|s| !s.session.project_id.is_nil())
    }

    // Called with the target gate held. Retiring the provider is deliberate:
    // merely cancelling the current helper would allow it to be relaunched.
    pub(super) fn stop_computer(
        &self,
        id: Uuid,
        rid: Uuid,
        turn: Option<Uuid>,
        sink: &EventSink,
    ) -> anyhow::Result<()> {
        let driver = self.driver(id, rid).context("runtime changed")?;
        anyhow::ensure!(self.computer_runtime(id), "Computer Use is not active");
        if let Some(turn) = turn {
            let state = self.task_state.lock();
            anyhow::ensure!(
                state
                    .sessions
                    .iter()
                    .find(|s| s.id == id)
                    .and_then(AgentSession::active_turn_id)
                    == Some(turn),
                "the requested turn has ended"
            );
        }
        driver.cancel();
        driver.cancel_computer_use();
        self.retire_runtime(id, rid);
        let result = self.interrupt_active(id);
        sink.computer_exited(id, rid, turn.is_some());
        result
    }

    pub(super) fn revoke_computer(&self, sink: &EventSink) -> anyhow::Result<()> {
        sink.revoke_computer();
        let targets: Vec<_> = self
            .seeds
            .lock()
            .iter()
            .filter_map(|(id, seed)| seed.computer_use.then_some(*id))
            .collect();
        let mut result = Ok(());
        for id in targets {
            let gate = self.gate(id);
            let _guard = gate.write();
            let runtime = self.sessions.lock().get(&id).map(|(rid, _)| *rid);
            if let Some(rid) = runtime
                && let Err(error) = self.stop_computer(id, rid, None, sink)
            {
                result = Err(error);
            }
        }
        result
    }

    pub fn forget(&self, id: Uuid) {
        self.seeds.lock().remove(&id);
        self.challenges.lock().remove(&id);
        self.cancelling.lock().remove(&id);
        self.stalled.lock().remove(&id);
        self.background.lock().remove(&id);
    }

    /// The forwarding worker holds this session's gate. A replaced driver's
    /// final notification must never detach its successor or clear its state.
    fn retire_runtime(&self, id: Uuid, rid: Uuid) {
        let removed = {
            let mut sessions = self.sessions.lock();
            if !sessions.get(&id).is_some_and(|(active, _)| *active == rid) {
                return;
            }
            sessions.remove(&id)
        };
        self.forget(id);
        drop(removed);
    }

    /// On a failed write the receiver is no longer draining events. Never
    /// let a reconnect attach to that dead channel. Try to durably settle
    /// the turn, retaining a blocker if even that write is unavailable.
    fn fail_writer(&self, id: Uuid, rid: Uuid) {
        let Some(driver) = self.driver(id, rid) else {
            return;
        };
        driver.cancel();
        self.retire_runtime(id, rid);
        if let Err(error) = self.interrupt_active(id) {
            self.stalled.lock().insert(id, rid);
            let mut event = launcher_diagnostics::Event::scoped("provider.writer_stalled", id, rid);
            event.classify_error_only(error.root_cause());
            event.error();
        }
    }

    /// Only an explicit close of the affected runtime or a fresh start
    /// may clear a failed write, after its interrupted status is durable.
    pub fn settle_stalled(&self, id: Uuid, rid: Option<Uuid>) -> anyhow::Result<()> {
        let stalled = self.stalled.lock().get(&id).copied();
        if let Some(active) =
            stalled.filter(|&active| rid.is_none_or(|requested| requested == active))
        {
            self.interrupt_active(id)?;
            self.stalled.lock().remove(&id);
            launcher_diagnostics::Event::scoped("provider.writer_settled", id, active).emit();
        }
        Ok(())
    }

    fn driver(&self, id: Uuid, runtime_id: Uuid) -> Option<DriverHandle> {
        self.sessions
            .lock()
            .get(&id)
            .filter(|(rid, _)| *rid == runtime_id)
            .map(|(_, driver)| driver.clone())
    }

    pub fn commit_snapshot(
        &self,
        request_id: Uuid,
        id: Uuid,
        command: Command,
        events: &EventSink,
    ) -> anyhow::Result<ResponsePayload> {
        let op = Operation::new(request_id, id, &command)?;
        let Command::CommitSession {
            expected_revision: expected,
            mut session,
        } = command
        else {
            unreachable!()
        };
        if request_id.is_nil()
            || id.is_nil()
            || id != session.id
            || !session.detail_loaded
            || !session.has_started()
            || session.active_turn_id().is_some()
        {
            bail!("a matching full session and nonempty operation ID are required")
        }
        if let Some(result) = self.task_store.replay_operation(&op)? {
            return Ok(result);
        }
        let mut state = self.task_state.lock();
        anyhow::ensure!(
            state.projects.iter().any(|p| p.id == session.project_id),
            "Register the project on this daemon first."
        );
        // A legacy queue repair is itself a committed revision.
        let mut current = state.sessions.iter_mut().find(|s| s.id == id);
        if let Some(session) = current.as_deref_mut() {
            self.task_store.hydrate(session)?;
        }
        let head = self.task_store.session_head(id)?;
        if head.deleted {
            bail!("the session was deleted at revision {}", head.revision)
        }
        if head.revision != expected {
            bail!(
                "session revision conflict: current revision {}; hydrate session before retry",
                head.revision
            )
        }
        if self
            .task_store
            .reconcile_incoming_queue(&mut session, current.as_deref())?
        {
            bail!("a queued message was removed or duplicated; hydrate session before retry")
        }
        // A revision authorizes a transcript edit, not moving a task.
        if let Some(stored) = current.as_deref() {
            anyhow::ensure!(
                stored.project_id == session.project_id && stored.workspace == session.workspace,
                "Task workspace changed. Reload this task."
            );
        } else {
            anyhow::ensure!(
                session.workspace.is_local(),
                "Start a worktree task on the daemon first."
            );
        }
        let mut queue_edited = !session.queued_messages.is_empty();
        if let Some(current) = current {
            queue_edited = current
                .queued_messages
                .iter()
                .map(|m| m.id)
                .ne(session.queued_messages.iter().map(|m| m.id));
            if current.active_turn_id().is_some()
                || current.runtime_event_cursor != session.runtime_event_cursor
            {
                bail!("the runtime owns this session; hydrate the latest snapshot")
            }
        }
        let projects = state.projects.clone();
        let observed = queue_ids(&session);
        self.task_store.update_with_change(
            &mut state,
            projects,
            vec![session],
            None,
            Some(&Change {
                session_id: id,
                expected: Some(expected),
                payload: if queue_edited {
                    r#"{"queueEdited":true}"#
                } else {
                    "{}"
                },
                kind: "snapshot",
                operation: Some(&op),
                terminal: false,
            }),
        )?;
        let result = self.task_store.session_head(id)?.response();
        events.remember_queue(id, observed, None);
        Ok(result)
    }

    pub fn interrupt_active(&self, id: Uuid) -> anyhow::Result<()> {
        let mut state = self.task_state.lock();
        let Some(s) = state.sessions.iter_mut().find(|s| s.id == id) else {
            return Ok(());
        };
        self.task_store.hydrate(s)?;
        if s.active_turn_id().is_none() {
            return Ok(());
        }
        let mut session = s.clone();
        reducer::interrupt(&mut session);
        let projects = state.projects.clone();
        self.task_store.update_with_change(
            &mut state,
            projects,
            vec![session],
            None,
            Some(&Change {
                session_id: id,
                expected: None,
                payload: "{}",
                kind: "interrupted",
                operation: None,
                terminal: true,
            }),
        )?;
        Ok(())
    }

    pub fn pending_challenges(&self, id: Uuid) -> Vec<SequencedEvent> {
        let mut pending: Vec<_> = self
            .challenges
            .lock()
            .get(&id)
            .into_iter()
            .flat_map(|requests| requests.values().cloned())
            .collect();
        pending.sort_unstable_by_key(|event| event.sequence);
        pending
    }

    pub fn control(
        &self,
        id: Uuid,
        rid: Uuid,
        request_id: Uuid,
        command: Command,
        sink: &EventSink,
    ) -> anyhow::Result<ResponsePayload> {
        let key = if request_id.is_nil() {
            Operation::control_id(rid, &command)
        } else {
            request_id
        };
        let mut op = Operation::new(key, id, &command)?;
        if let Some(result) = self.task_store.replay_operation(&op)? {
            return Ok(result);
        }
        let driver = self
            .driver(id, rid)
            .context("the session runtime is no longer active")?;
        let challenge = match &command {
            Command::Respond { request_id, .. } => Some((false, request_id.clone())),
            Command::RespondUserInput { request_id, .. } => Some((true, request_id.clone())),
            _ => None,
        };
        if let Some(key) = &challenge {
            let challenges = self.challenges.lock();
            let pending = challenges
                .get(&id)
                .and_then(|set| set.get(key))
                .filter(|event| event.runtime_id == rid)
                .context("the provider challenge is no longer pending")?;
            if let Command::Respond { option_id, .. } = &command {
                anyhow::ensure!(
                    pending.event.payload["options"]
                        .as_array()
                        .is_some_and(|options| options
                            .iter()
                            .any(|option| option["id"] == option_id.as_str())),
                    "the answer is not an offered permission option"
                );
            }
        }
        let cancelling = matches!(command, Command::Cancel | Command::CancelTurn { .. });
        if challenge.is_some() || cancelling {
            op.turn_id = self
                .task_state
                .lock()
                .sessions
                .iter()
                .find(|s| s.id == id)
                .and_then(AgentSession::active_turn_id);
        }
        if let Command::CancelTurn { turn_id } = &command {
            anyhow::ensure!(op.turn_id == Some(*turn_id), "the requested turn has ended");
        }
        if matches!(command, Command::Cancel) {
            anyhow::ensure!(
                !self.managed_runtime(id) && !self.computer_runtime(id),
                "stop requires the observed turn identity"
            );
        }
        if cancelling && self.cancelling.lock().contains(&id) {
            return Ok(ResponsePayload::Ack);
        }
        let stop_computer = cancelling && self.computer_runtime(id);
        self.task_store.begin_external(&op)?;
        let operation = command.operation_name();
        let result = (|| -> anyhow::Result<_> {
            let response = if stop_computer {
                // Preview subscriptions are independent of execution. Even
                // before the first screenshot, Stop retires the privileged
                // provider and all its helpers under the same session gate.
                self.stop_computer(id, rid, op.turn_id, sink)?;
                ResponsePayload::Ack
            } else {
                handle_driver_command(&driver, command)?
            };
            if challenge.is_some() || cancelling {
                let mut event =
                    launcher_diagnostics::Event::scoped("provider.control_dispatched", id, rid);
                event.request = (!request_id.is_nil()).then_some(request_id);
                event.turn = op.turn_id;
                event.operation = Some(operation);
                event.emit();
            }
            if cancelling && !stop_computer && op.turn_id.is_some() {
                self.cancelling.lock().insert(id);
                driver.cancel_computer_use();
            }
            if let Some(challenge) = challenge {
                self.resolve_challenge(id, sink, challenge.1, Some(challenge.0))?;
            }
            Ok(response)
        })();
        if stop_computer && result.is_ok() {
            // Retirement committed the interruption synchronously. There is
            // no remaining worker to finish a dispatched control later.
            op.turn_id = None;
        }
        self.task_store.finish_external(&op, result.as_ref().ok())?;
        result
    }

    /// Use the same durable resolution for provider withdrawals and client
    /// replies. An operation replay never gets here. Only reveal an older
    /// request when the removed one occupied that kind of control.
    fn resolve_challenge(
        &self,
        id: Uuid,
        sink: &EventSink,
        request_id: String,
        input: Option<bool>,
    ) -> anyhow::Result<()> {
        let pending = self.pending_challenges(id);
        let Some(removed) = pending.iter().find(|e| {
            e.event.payload["requestId"] == request_id
                && input.is_none_or(|input| input == (e.event.kind == "userInputRequested"))
        }) else {
            return Ok(());
        };
        // RequestResolved predates separate permission and user-input ids. A
        // reply to one must not withdraw the other when the ids coincide.
        let sibling = pending.iter().find(|e| {
            input.is_some()
                && e.event.payload["requestId"] == request_id
                && e.event.kind != removed.event.kind
        });
        let mut changes = vec![DriverEvent::RequestResolved { request_id }];
        if let Some(sibling) = sibling {
            changes.push(event_from_wire(sibling.event.clone())?);
        }
        if let Some(next) = pending
            .iter()
            .rev()
            .find(|e| e.event.kind == removed.event.kind && e.sequence != removed.sequence)
            && next.sequence < removed.sequence
        {
            changes.push(event_from_wire(next.event.clone())?);
        }
        self.commit_batch(id, sink, &changes, None)
    }

    pub fn observe_runtime(&self, id: Uuid, sink: &EventSink) {
        if let Some(seed) = self.seeds.lock().get_mut(&id) {
            seed.last_active = Instant::now();
            sink.update_observers(&mut seed.observers, true);
        }
    }

    fn may_retire(&self, id: Uuid, now: Instant) -> bool {
        if !self.seeds.lock().get(&id).is_some_and(|seed| {
            now.saturating_duration_since(seed.last_active) >= Duration::from_secs(30 * 60)
                && seed.pending_steers.is_empty()
                && seed.legacy_steers.is_empty()
                && seed.observers.len() < 2
        }) || self.challenges.lock().contains_key(&id)
            || self.cancelling.lock().contains(&id)
            || self.stalled.lock().contains_key(&id)
            || self
                .background
                .lock()
                .get(&id)
                .is_some_and(|s| !s.live.is_empty())
        {
            return false;
        }
        self.task_state
            .lock()
            .sessions
            .iter()
            .find(|s| s.id == id)
            .is_none_or(|s| {
                s.provider_cursor.is_some()
                    && !s.is_busy()
                    && s.active_turn_id().is_none()
                    && s.queued_messages.is_empty()
                    && s.thread_goal
                        .as_ref()
                        .is_none_or(|goal| goal.status.is_terminal())
            })
    }

    pub fn apply_options(
        &self,
        id: Uuid,
        rid: Uuid,
        options: launcher_protocol::WireSessionOptions,
    ) -> anyhow::Result<ResponsePayload> {
        let driver = self.driver(id, rid).context("session no longer active")?;
        let mode = decode_enum(&options.mode)?;
        let (provider, changed) = {
            let seeds = self.seeds.lock();
            let seed = seeds.get(&id).context("missing start options")?;
            anyhow::ensure!(
                !seed.options_stale,
                "provider settings require a runtime restart"
            );
            let current = &seed.session;
            anyhow::ensure!(
                current.provider.access_modes().contains(&mode),
                "unsupported access mode"
            );
            if options.context_window.is_some() && options.context_window != current.context_window
            {
                anyhow::ensure!(
                    current.provider.supports_context_selection(),
                    "unsupported context window"
                );
            }
            if options.service_tier.is_some() && options.service_tier != current.service_tier {
                anyhow::ensure!(
                    current.provider.supports_service_tier(),
                    "unsupported service tier"
                );
            }
            if current.provider == ProviderKind::Fx && options.reasoning_effort.is_some() {
                anyhow::ensure!(
                    options.reasoning_effort == current.reasoning_effort,
                    "unsupported reasoning effort"
                );
            }
            (
                current.provider,
                [
                    ("mode", current.runtime_mode != mode),
                    ("model", current.model != options.model),
                    (
                        "reasoningEffort",
                        current.reasoning_effort != options.reasoning_effort,
                    ),
                    ("serviceTier", current.service_tier != options.service_tier),
                    (
                        "contextWindow",
                        current.context_window != options.context_window,
                    ),
                ],
            )
        };
        // The driver can wait for an RPC acknowledgement. No registry or
        // persistence lock may be held across this boundary.
        let applied = driver.apply_options(SessionOptions {
            mode,
            model: options.model.clone(),
            reasoning_effort: options.reasoning_effort.clone(),
            service_tier: options.service_tier.clone(),
            context_window: options.context_window.clone(),
        });
        let mut seeds = self.seeds.lock();
        let seed = seeds
            .get_mut(&id)
            .context("runtime retired during update")?;
        seed.last_active = Instant::now();
        seed.options_stale = !applied;
        if applied {
            seed.revision = seed.revision.saturating_add(1);
            let current = &mut seed.session;
            current.runtime_mode = mode;
            current.model.clone_from(&options.model);
            current
                .reasoning_effort
                .clone_from(&options.reasoning_effort);
            current.service_tier.clone_from(&options.service_tier);
            current.context_window.clone_from(&options.context_window);
        }
        let revision = seed.revision;
        drop(seeds);
        if applied && changed.iter().any(|(_, changed)| *changed) {
            // Keep the live value queryable even when the durable update
            // fails. A lost client reply must not roll the provider back.
            let mut state = self.task_state.lock();
            if let Some(session) = state.sessions.iter().find(|s| s.id == id) {
                let mut updated = session.clone();
                updated.runtime_mode = mode;
                updated.model = options.model;
                updated.reasoning_effort = options.reasoning_effort;
                updated.service_tier = options.service_tier;
                updated.context_window = options.context_window;
                let projects = state.projects.clone();
                self.task_store
                    .update_sessions(&mut state, projects, vec![updated], None)?;
            }
        }
        let fields = changed
            .into_iter()
            .filter(|(_, changed)| *changed)
            .map(|(name, _)| {
                let status = if !applied {
                    "restartRequired"
                } else if provider == ProviderKind::Codex
                    || (provider == ProviderKind::OpenCode && name != "mode")
                {
                    "nextTurn"
                } else {
                    "applied"
                };
                (name.to_string(), status.to_string())
            })
            .collect();
        Ok(ResponsePayload::OptionsApplied {
            applied,
            revision,
            fields,
        })
    }

    // Legacy clients only send text. Register it before dispatch so that a
    // delayed or duplicate reply cannot be mistaken for a new user message.
    pub fn legacy_steer(
        &self,
        id: Uuid,
        rid: Uuid,
        prompt: String,
    ) -> anyhow::Result<ResponsePayload> {
        let driver = self
            .driver(id, rid)
            .context("the session runtime is no longer active")?;
        self.validate_workspace(id)?;
        if let Some(seed) = self.seeds.lock().get_mut(&id) {
            anyhow::ensure!(
                !seed.options_stale,
                "provider settings require a runtime restart"
            );
            anyhow::ensure!(
                !seed
                    .pending_steers
                    .iter()
                    .any(|r| r.submission.content == prompt),
                "a matching steer is awaiting acknowledgement"
            );
            seed.legacy_steers.push(prompt.clone());
        }
        driver.steer(prompt);
        Ok(ResponsePayload::Ack)
    }

    pub fn steer(
        &self,
        id: Uuid,
        rid: Uuid,
        request_id: Uuid,
        command: Command,
        sink: &EventSink,
    ) -> anyhow::Result<ResponsePayload> {
        let Command::Steer {
            prompt,
            turn_id,
            submission: Some(submission),
            context,
        } = command
        else {
            bail!("missing steer submission")
        };
        let submission = *submission;
        let driver = self
            .driver(id, rid)
            .context("the session runtime is no longer active")?;
        self.validate_workspace(id)?;
        let turn_id = turn_id.context("steer requires an active turn")?;
        anyhow::ensure!(
            prompt == submission.content && !prompt.trim().is_empty(),
            "mismatched steer payload"
        );
        let just_finished = {
            let state = self.task_state.lock();
            let session = state
                .sessions
                .iter()
                .find(|s| s.id == id)
                .context("session not found")?;
            if session.messages.iter().any(|m| m.id == submission.id)
                || session
                    .pending_steers
                    .iter()
                    .flatten()
                    .any(|m| m.id == submission.id)
            {
                return Ok(ResponsePayload::Ack);
            }
            let finished = session.active_turn_id().is_none()
                && session.turns.last().is_some_and(|t| t.id == turn_id);
            anyhow::ensure!(
                finished || session.active_turn_id() == Some(turn_id),
                "the requested turn has ended"
            );
            finished
        };
        let mut seeds = self.seeds.lock();
        let seed = seeds.get_mut(&id).context("runtime has no start options")?;
        // Replaying one request must be a no-op. An explicit second attempt
        // from a queued row has a fresh request ID and keeps its message ID.
        let key = if request_id.is_nil() {
            submission.id
        } else {
            request_id
        };
        if seed.steer_ids.contains(&key) {
            return Ok(ResponsePayload::Ack);
        }
        if context.is_some() {
            seed.validate_context(context.as_deref())?;
        }
        if submission.attachments.iter().any(|a| a.tag.is_some()) {
            drop(seeds);
            crate::attachments::validate_tagged_prompt(
                self.task_store.path(),
                submission.display_content.as_deref().unwrap_or(&prompt),
                &prompt,
                &submission.attachments,
            )?;
            seeds = self.seeds.lock();
        }
        let seed = seeds.get_mut(&id).context("runtime has no start options")?;
        let mut receipt = SteerReceipt {
            turn_id,
            submission,
            evidence: None,
            outcome: SteerOutcome::Unconfirmed,
            reason: None,
        };
        // Only one outstanding request per transport string. Some drivers
        // expose the echoed text as their only correlation key.
        if just_finished
            || !driver.supports_steer()
            || seed.options_stale
            || seed.legacy_steers.contains(&prompt)
            || self.cancelling.lock().contains(&id)
            || seed
                .pending_steers
                .iter()
                .any(|r| r.submission.content == prompt)
        {
            receipt.outcome = SteerOutcome::Queued;
            drop(seeds);
            self.commit_batch(
                id,
                sink,
                &[DriverEvent::SteerReceipt(Box::new(receipt))],
                None,
            )?;
            if let Some(seed) = self.seeds.lock().get_mut(&id) {
                seed.steer_ids.insert(key);
            }
            if just_finished {
                self.wake_queue(id, turn_id);
            }
        } else {
            drop(seeds);
            receipt.outcome = SteerOutcome::Pending;
            self.commit_batch(
                id,
                sink,
                &[DriverEvent::SteerReceipt(Box::new(receipt.clone()))],
                None,
            )?;
            receipt.outcome = SteerOutcome::Unconfirmed;
            let mut seeds = self.seeds.lock();
            let seed = seeds
                .get_mut(&id)
                .context("runtime replaced during steer")?;
            seed.steer_ids.insert(key);
            seed.pending_steers.push(receipt);
            drop(seeds);
            driver.steer(prompt);
        }
        Ok(ResponsePayload::Ack)
    }

    fn settle_steers(&self, id: Uuid, event: DriverEvent, output: &mut Vec<DriverEvent>) {
        use DriverEvent::*;
        let (message, outcome, reason) = match &event {
            SteerAccepted { message } => (message, SteerOutcome::Accepted, None),
            SteerRejected { message, reason } => {
                (message, SteerOutcome::Queued, Some(reason.clone()))
            }
            SteerUnconfirmed { message, reason } => {
                (message, SteerOutcome::Unconfirmed, Some(reason.clone()))
            }
            TurnFinished { .. } | ProcessExited => {
                if let Some(seed) = self.seeds.lock().get_mut(&id) {
                    seed.legacy_steers.clear();
                    for mut receipt in seed.pending_steers.drain(..) {
                        receipt.reason =
                            Some("The turn ended without a provider acknowledgement".into());
                        output.push(SteerReceipt(Box::new(receipt)));
                    }
                }
                output.push(event);
                return;
            }
            _ => {
                output.push(event);
                return;
            }
        };
        let mut seeds = self.seeds.lock();
        let Some(seed) = seeds.get_mut(&id) else {
            output.push(event);
            return;
        };
        if let Some(index) = seed
            .pending_steers
            .iter()
            .position(|r| &r.submission.content == message)
        {
            let mut receipt = seed.pending_steers.remove(index);
            receipt.outcome = outcome;
            if outcome == SteerOutcome::Accepted {
                use crate::model::SteerEvidence;
                receipt.evidence = Some(match seed.session.provider {
                    ProviderKind::Amp => SteerEvidence::Written,
                    ProviderKind::Codex | ProviderKind::Claude => SteerEvidence::Recorded,
                    _ => SteerEvidence::ProviderAccepted,
                });
            }
            receipt.reason = reason;
            output.push(SteerReceipt(Box::new(receipt)));
        } else if let Some(index) = seed.legacy_steers.iter().position(|text| text == message) {
            seed.legacy_steers.remove(index);
            output.push(event);
        }
    }

    pub fn submit(
        &self,
        id: Uuid,
        rid: Uuid,
        request_id: Uuid,
        command: &Command,
        sink: &EventSink,
    ) -> anyhow::Result<ResponsePayload> {
        if self.stalled.lock().contains_key(&id) {
            bail!("the session writer stopped; close the runtime and review pending work")
        }
        let started = Instant::now();
        let mut operation = Operation::new(request_id, id, command)?;
        if let Some(result) = self.task_store.replay_operation(&operation)? {
            return Ok(result);
        }
        let Command::Prompt {
            prompt,
            turn_id,
            message_id,
            context,
        } = command
        else {
            unreachable!()
        };
        let driver = self
            .driver(id, rid)
            .context("the session runtime is no longer active")?;
        if let Some(seed) = self.seeds.lock().get_mut(&id) {
            seed.last_active = Instant::now();
            seed.validate_context(context.as_deref())?;
        }
        let (turn_id, message_id) = {
            let mut state = self.task_state.lock();
            let current = state.sessions.iter_mut().find(|s| s.id == id);
            let current = if let Some(session) = current {
                self.task_store.hydrate(session)?;
                Some(session)
            } else {
                None
            };
            let turn_id = turn_id
                .or_else(|| current.as_deref().and_then(AgentSession::active_turn_id))
                .unwrap_or_else(Uuid::new_v4);
            let message_id = message_id
                .or_else(|| {
                    current.and_then(|s| {
                        s.messages
                            .iter()
                            .find(|m| m.turn_id == Some(turn_id) && m.role == MessageRole::User)
                            .map(|m| m.id)
                    })
                })
                .unwrap_or_else(Uuid::new_v4);
            (turn_id, message_id)
        };
        // A legacy caller may omit its turn ID but still target the already
        // running turn. Resolve that identity before accepting any new work.
        if operation.turn_id.is_none() {
            operation.turn_id = Some(turn_id);
            if let Some(result) = self.task_store.replay_operation(&operation)? {
                return Ok(result);
            }
        }
        if let Some(context) = context {
            crate::attachments::validate_tagged_prompt(
                self.task_store.path(),
                context.display_content.as_deref().unwrap_or(prompt),
                prompt,
                &context.attachments,
            )?;
        }
        self.validate_workspace(id)?;
        self.commit_batch(
            id,
            sink,
            &[DriverEvent::PromptSubmitted {
                context: context.clone(),
                message: prompt.clone(),
                turn_id,
                message_id,
            }],
            Some(&operation),
        )?;
        // Only this edge has a provider side effect. Recovery and replay only
        // read the accepted identity and never cross this edge a second time.
        // Claim the queue after durable acceptance, before a synchronous reply.
        sink.claim_prompt_owner();
        let mut metric = launcher_diagnostics::Event::scoped("provider.prompt_dispatched", id, rid);
        metric.turn = Some(turn_id);
        metric.request = Some(request_id);
        if let Some(seed) = self.seeds.lock().get_mut(&id) {
            metric.source = Some(if seed.has_dispatched { "warm" } else { "cold" });
            seed.has_dispatched = true;
            metric.provider = Some(seed.session.provider.id());
            // Keep the completed turn's request IDs through the interval
            // when a late delivery or an explicit queue removal can race.
            seed.steer_ids.clear();
            seed.submitted = Some((turn_id, started));
            seed.reported_quiet = false;
            sink.update_observers(&mut seed.observers, true);
        }
        driver.prompt(prompt.clone());
        metric.elapsed_ms = Some(started.elapsed().as_millis() as u64);
        metric.emit();
        Ok(ResponsePayload::Ack)
    }

    pub(super) fn commit_batch(
        &self,
        id: Uuid,
        sink: &EventSink,
        events: &[DriverEvent],
        op: Option<&Operation>,
    ) -> anyhow::Result<()> {
        self.commit_with_outputs(id, sink, events, op, &[])
    }

    fn commit_with_outputs(
        &self,
        id: Uuid,
        sink: &EventSink,
        events: &[DriverEvent],
        op: Option<&Operation>,
        outputs: &[ToolOutput],
    ) -> anyhow::Result<()> {
        let mut cursor = sink.next_cursor().context("runtime generation changed")?;
        cursor.sequence += events.len().saturating_sub(1) as u64;
        let mut wire = events
            .iter()
            .cloned()
            .map(event_to_wire)
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut still_waiting = false;
        let mut connected_instance = None;
        for (index, event) in events.iter().enumerate() {
            if matches!(event, DriverEvent::Connected { .. }) {
                connected_instance = self
                    .seeds
                    .lock()
                    .get(&id)
                    .and_then(|seed| seed.session.provider_instance_id.clone());
                wire[index].provider_instance_id = connected_instance.as_deref().map(Into::into);
            }
            if let DriverEvent::RequestResolved { request_id } = event {
                still_waiting = self
                    .challenges
                    .lock()
                    .get(&id)
                    .is_some_and(|set| set.keys().any(|(_, key)| key != request_id));
                wire[index].payload["stillWaiting"] = Value::Bool(still_waiting);
            }
        }
        let terminal = events.iter().any(|e| {
            matches!(
                e,
                DriverEvent::TurnFinished { .. } | DriverEvent::ProcessExited
            )
        });
        let interrupted = events
            .iter()
            .any(|event| matches!(event, DriverEvent::ProcessExited));
        let cancelled = terminal && self.cancelling.lock().contains(&id);
        // Record the outcome observed by this daemon, including the case
        // where a provider reports success after acknowledging cancellation.
        let blocked = terminal
            && (self.challenges.lock().contains_key(&id)
                || events.iter().any(|e| {
                    matches!(
                        e,
                        DriverEvent::Permission { .. } | DriverEvent::UserInputRequested { .. }
                    )
                }));
        if cancelled {
            for event in &mut wire {
                if event.kind == "turnFinished" {
                    event.payload["success"] = Value::Bool(false);
                    event.payload["interrupted"] = Value::Bool(true);
                }
            }
        }
        let mut completed_turn = None;
        let mut batch_turn = None;
        #[derive(Serialize)]
        struct Batch<'a> {
            cursor: &'a crate::model::RuntimeEventCursor,
            events: &'a [WireDriverEvent],
        }
        let payload = serde_json::to_string(&Batch {
            cursor: &cursor,
            events: &wire,
        })?;
        {
            let lock_started = Instant::now();
            let mut state = self.task_state.lock();
            let waited = lock_started.elapsed();
            if self.removed_session_ids.lock().contains(&id) {
                bail!("the task has been deleted")
            }
            let change = Change {
                session_id: id,
                expected: None,
                payload: &payload,
                kind: if interrupted {
                    "interrupted"
                } else if cancelled {
                    "cancelled"
                } else if op.is_some() {
                    "prompt"
                } else {
                    "provider"
                },
                operation: op,
                terminal,
            };
            let mut apply = |session: &mut AgentSession| -> anyhow::Result<()> {
                batch_turn = session.active_turn_id();
                if op.is_some()
                    && session.provider_cursor.is_none()
                    && let Some(seed) = self.seeds.lock().get(&id)
                {
                    session.provider_cursor = seed.session.provider_cursor.clone();
                    session.provider_instance_id = seed.session.provider_instance_id.clone();
                }
                for event in events {
                    if !cancelled
                        && !blocked
                        && matches!(event, DriverEvent::TurnFinished { success: true, .. })
                    {
                        completed_turn = session.active_turn_id();
                    }
                    if cancelled && matches!(event, DriverEvent::TurnFinished { .. }) {
                        reducer::interrupt(session);
                    } else {
                        reducer::apply(session, event)?;
                    }
                }
                // Bind on successful connection only. A failed resume must
                // leave both the prior native cursor and its origin intact.
                if connected_instance.is_some() {
                    session.provider_instance_id.clone_from(&connected_instance);
                }
                if still_waiting && session.active_turn_id().is_some() {
                    session.status = SessionStatus::Waiting;
                }
                session.runtime_event_cursor = Some(cursor);
                batch_turn = batch_turn.or_else(|| session.active_turn_id());
                Ok(())
            };
            if let Some(index) = state.sessions.iter().position(|s| s.id == id) {
                self.task_store
                    .apply_runtime(&mut state, index, &change, events, outputs, apply)?;
            } else {
                if !outputs.is_empty() {
                    return Err(tool_outputs::missing_session());
                }
                let mut projects = state.projects.clone();
                let mut seeds = self.seeds.lock();
                let seed = seeds
                    .get_mut(&id)
                    .context("the session has no start options")?;
                if !events.iter().any(|e| {
                    matches!(
                        e,
                        DriverEvent::PromptSubmitted { .. }
                            | DriverEvent::TurnStarted
                            | DriverEvent::GoalUpdated(Some(_))
                    )
                }) {
                    for event in events {
                        reducer::apply(&mut seed.session, event)?;
                    }
                    drop(seeds);
                    drop(state);
                    // Some providers challenge during initialization. Attach,
                    // respond and withdrawal must also work before prompt #1.
                    return self.publish(id, sink, cursor, events, wire, None);
                }
                let mut session = seed.session.clone();
                session.project_id = if !session.project_id.is_nil() {
                    anyhow::ensure!(
                        projects.iter().any(|p| p.id == session.project_id),
                        "project no longer available"
                    );
                    session.project_id
                } else if let Some(project) = projects.iter().find(|p| p.path == seed.cwd) {
                    project.id
                } else {
                    let project = Project::from_path(seed.cwd.clone());
                    let key = project.id;
                    projects.push(project);
                    key
                };
                drop(seeds);
                apply(&mut session)?;
                self.task_store.update_with_change(
                    &mut state,
                    projects,
                    vec![session],
                    None,
                    Some(&change),
                )?;
            }
            let elapsed = lock_started.elapsed();
            drop(state);
            if elapsed >= Duration::from_millis(8) || cursor.sequence.is_multiple_of(64) {
                let mut metric = launcher_diagnostics::Event::scoped(
                    "provider.persist_batch",
                    id,
                    cursor.runtime_id,
                );
                metric.wait_ms = Some(waited.as_millis() as u64);
                metric.turn = batch_turn;
                metric.stage_ms = Some(elapsed.saturating_sub(waited).as_millis() as u64);
                metric.count = Some(events.len());
                metric.output_bytes = Some(payload.len() as u64);
                if elapsed >= Duration::from_millis(8) {
                    metric.warn();
                } else {
                    metric.emit();
                }
            }
        }
        self.publish(id, sink, cursor, events, wire, completed_turn)
    }

    fn publish(
        &self,
        id: Uuid,
        sink: &EventSink,
        cursor: crate::model::RuntimeEventCursor,
        events: &[DriverEvent],
        wire: Vec<WireDriverEvent>,
        completed_turn: Option<Uuid>,
    ) -> anyhow::Result<()> {
        for (index, event) in events.iter().enumerate() {
            match event {
                DriverEvent::Permission { request_id, .. }
                | DriverEvent::UserInputRequested { request_id, .. } => {
                    let key = (
                        matches!(event, DriverEvent::UserInputRequested { .. }),
                        request_id.clone(),
                    );
                    self.challenges.lock().entry(id).or_default().insert(
                        key,
                        SequencedEvent {
                            session_id: id,
                            runtime_id: cursor.runtime_id,
                            epoch: cursor.epoch,
                            sequence: cursor.sequence - (events.len() - 1 - index) as u64,
                            event: wire[index].clone(),
                        },
                    );
                }
                DriverEvent::RequestResolved { request_id } => {
                    self.challenges.lock().retain(|sid, set| {
                        if *sid != id {
                            return true;
                        }
                        set.retain(|key, _| key.1 != *request_id);
                        !set.is_empty()
                    });
                }
                DriverEvent::SteerReceipt(receipt) => {
                    let mut event = launcher_diagnostics::Event::scoped(
                        "provider.steer_receipt",
                        id,
                        cursor.runtime_id,
                    );
                    event.turn = Some(receipt.turn_id);
                    event.source = Some(match receipt.outcome {
                        SteerOutcome::Pending => "pending",
                        SteerOutcome::Accepted => "accepted",
                        SteerOutcome::Queued => "queued",
                        SteerOutcome::Unconfirmed => "unconfirmed",
                    });
                    if receipt.outcome == SteerOutcome::Unconfirmed {
                        event.warn();
                    } else {
                        event.emit();
                    }
                }
                DriverEvent::TurnFinished { .. } | DriverEvent::ProcessExited => {
                    // A replacement driver may publish a fresh cursor for a
                    // session whose last turn belonged to its predecessor.
                    if let Some(seed) = self.seeds.lock().get_mut(&id) {
                        seed.completed_turn = completed_turn;
                        seed.submitted = None;
                    }
                    self.challenges.lock().remove(&id);
                    self.cancelling.lock().remove(&id);
                }
                _ => {}
            }
        }
        for frame in wire {
            sink.send(frame)?;
        }
        if let Some(turn) = completed_turn {
            self.set_unread(id, Some(turn), sink);
        }
        Ok(())
    }

    pub fn child_generation(&self, id: Uuid) -> Option<Uuid> {
        self.background
            .lock()
            .get(&id)
            .map(|state| state.generation)
    }

    pub fn can_stop_subagent(&self, id: Uuid, key: &BackgroundWorkKey, control: &str) -> bool {
        self.background
            .lock()
            .get(&id)
            .is_some_and(|state| state.stoppable(key, control))
    }

    pub fn subagent_snapshot(
        &self,
        id: Uuid,
        rid: Uuid,
        sink: &EventSink,
    ) -> anyhow::Result<Option<Vec<SequencedEvent>>> {
        // The session read gate keeps this snapshot consistent with the
        // watermark without advancing replay or broadcasting to other clients.
        let Some(cursor) = sink.attachment_cursor(rid) else {
            return Ok(None);
        };
        let items = self
            .background
            .lock()
            .get(&id)
            .map(|state| state.snapshot())
            .unwrap_or_default();
        let frames = items
            .into_iter()
            .map(|item| {
                Ok(SequencedEvent {
                    session_id: id,
                    runtime_id: rid,
                    epoch: cursor.epoch,
                    sequence: cursor.sequence,
                    event: event_to_wire(DriverEvent::BackgroundWork(
                        BackgroundWorkEvent::Upsert(item),
                    ))?,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Some(frames))
    }

    // The caller holds the session write gate across the queue check and
    // submission so a client save cannot claim the same queued prompt.
    fn resume_queue(
        &self,
        id: Uuid,
        rid: Uuid,
        sink: &EventSink,
        provider_checked: bool,
    ) -> anyhow::Result<bool> {
        // Always process the provider backlog before dispatch. Only a legacy
        // submitter can own the queue while its socket remains connected.
        if self.cancelling.lock().contains(&id) || self.challenges.lock().contains_key(&id) {
            return Ok(false);
        }
        let ready = provider_checked && sink.can_resume_queue();
        let (message, cwd) = {
            let state = self.task_state.lock();
            let Some(session) = state.sessions.iter().find(|s| s.id == id) else {
                return Ok(false);
            };
            let (Some(last), Some(message)) =
                (session.turns.last(), session.queued_messages.first())
            else {
                return Ok(false);
            };
            if session.status != SessionStatus::Idle
                || last.status != crate::model::TurnStatus::Completed
                || self
                    .seeds
                    .lock()
                    .get(&id)
                    .and_then(|seed| seed.completed_turn)
                    != Some(last.id)
            {
                return Ok(false);
            }
            if !ready {
                return Ok(true);
            }
            // A metadata save can outlive the client that requested a change.
            // Never let disconnect bypass the foreground options check. An
            // absent selection permits the driver's resolved default.
            let seeds = self.seeds.lock();
            let seed = seeds.get(&id).context("runtime no longer active")?;
            let live = &seed.session;
            anyhow::ensure!(
                !seed.options_stale
                    && live.provider == session.provider
                    && (live.project_id.is_nil()
                        || (live.project_id == session.project_id
                            && live.workspace == session.workspace
                            && live.agent_preset == session.agent_preset))
                    && live.runtime_mode == session.runtime_mode
                    && (session.model.is_none() || live.model == session.model)
                    && (session.reasoning_effort.is_none()
                        || live.reasoning_effort == session.reasoning_effort)
                    && (session.service_tier.is_none()
                        || live.service_tier == session.service_tier)
                    && (session.context_window.is_none()
                        || live.context_window == session.context_window),
                "queued task requires updated provider settings"
            );
            let target = session.workspace.path().or_else(|| {
                state
                    .projects
                    .iter()
                    .find(|p| p.id == session.project_id)
                    .map(|p| p.path.as_path())
            });
            anyhow::ensure!(
                target == Some(seed.cwd.as_path()),
                "queued task workspace changed"
            );
            (message.clone(), seed.cwd.clone())
        };
        // No filesystem calls under the shared task-state lock.
        anyhow::ensure!(cwd.is_dir(), "queued task workspace is unavailable");
        crate::attachments::validate_tagged_prompt(
            self.task_store.path(),
            message
                .display_content
                .as_deref()
                .unwrap_or(&message.content),
            &message.content,
            &message.attachments,
        )?;
        let message_id = message.id;
        self.submit(
            id,
            rid,
            message_id,
            &Command::Prompt {
                context: None,
                prompt: message.content,
                turn_id: Some(Uuid::new_v4()),
                message_id: Some(message_id),
            },
            sink,
        )?;
        Ok(false)
    }

    fn commit_durable(
        &self,
        id: Uuid,
        sink: &EventSink,
        events: &mut [DriverEvent],
        outputs: &mut Vec<ToolOutput>,
    ) -> anyhow::Result<()> {
        let result = self.commit_with_outputs(id, sink, events, None, outputs);
        if !outputs.is_empty()
            && let Err(error) = &result
            && tool_outputs::failed(error)
        {
            // The optional cache failed inside the transaction, before fan-out.
            // No other error is retryable here, including a failed socket send.
            let mut event = launcher_diagnostics::Event::scoped(
                "provider.tool_output_fallback",
                id,
                sink.next_cursor()
                    .map_or(Uuid::nil(), |cursor| cursor.runtime_id),
            );
            event.count = Some(outputs.len());
            event.classify_error_only(error.root_cause());
            event.warn();
            for output in outputs.drain(..) {
                output.restore(events);
            }
            return self.commit_batch(id, sink, events, None);
        }
        outputs.clear();
        result
    }

    pub fn forward(
        weak: Weak<Self>,
        id: Uuid,
        rid: Uuid,
        provider: ProviderKind,
        (receiver, queue_changed): (
            crossbeam_channel::Receiver<DriverEvent>,
            crossbeam_channel::Receiver<()>,
        ),
        quota: Arc<crate::quota_coordinator::QuotaCoordinator>,
        sink: EventSink,
    ) {
        // A fresh driver can reuse provider ids and even a client-selected
        // runtime id. Reattaching to this driver keeps the same generation.
        let generation = Uuid::new_v4();
        let mut timing = ProviderTiming::default();
        let mut waiting_for_owner = false;
        let mut before_wake = None;
        let maintenance = crossbeam_channel::tick(MAINTENANCE_INTERVAL);
        let mut polling = false;
        let mut refresh = crossbeam_channel::never::<Instant>();
        loop {
            // Check on every iteration. A busy stream of background frames
            // may never time out, and an exit may be queued behind them.
            if waiting_for_owner && sink.can_resume_queue() {
                waiting_for_owner = false;
                before_wake = Some(receiver.len());
            }
            let (first, owner_check) = if before_wake.is_some() {
                before_queue_wake(&receiver, &mut before_wake)
            } else if waiting_for_owner {
                match receiver.recv_timeout(Duration::from_millis(500)) {
                    Ok(event) => (Some(event), false),
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => (None, true),
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                        (Some(DriverEvent::ProcessExited), false)
                    }
                }
            } else {
                // A reader can die without its explicit exit notification.
                // Commit that interruption once, after the queued frames.
                crossbeam_channel::select_biased! {
                    recv(queue_changed) -> wake => {
                        if wake.is_err() { return; }
                        before_wake = Some(receiver.len());
                        continue;
                    }
                    recv(refresh) -> _ => {
                        let Some(tasks) = weak.upgrade() else { return };
                        let gate = tasks.gate(id);
                        let _guard = gate.read();
                        let Some(driver) = tasks.driver(id, rid) else { return };
                        driver.refresh_background_work();
                        continue;
                    }
                    recv(maintenance) -> _ => {
                        let Some(tasks) = weak.upgrade() else {return};
                        let gate=tasks.gate(id);
                        let _guard=gate.write();
                        if tasks.driver(id,rid).is_none() {return}
                        if let Some(seed)=tasks.seeds.lock().get_mut(&id){
                            sink.update_observers(&mut seed.observers,false);
                            if let Some(mut event) = seed.quiet_event(rid, Instant::now()) {
                                event.count = Some(receiver.len());
                                event.emit();
                            }
                        }
                        if receiver.is_empty() && tasks.may_retire(id, Instant::now()) {
                            tasks.retire_runtime(id,rid);
                            launcher_diagnostics::Event::scoped("provider.idle_retired", id, rid).emit();
                            let _=sink.send(WireDriverEvent::new("processExited",Value::Null));
                            return;
                        }
                        continue;
                    }
                    recv(receiver) -> frame => (Some(frame.unwrap_or(DriverEvent::ProcessExited)), false),
                }
            };
            let Some(tasks) = weak.upgrade() else { return };
            tasks.writing.fetch_add(1, Ordering::AcqRel);
            let _pending = Pending(&tasks.writing);
            let mut batch = first.into_iter().collect::<Vec<_>>();
            // Coalesce only adjacent deltas of the same kind. An activity,
            // prompt boundary or terminal frame always flushes immediately.
            let deadline = Instant::now() + Duration::from_millis(100);
            while !timing.first_text(batch.last())
                && matches!(batch.last(),Some(DriverEvent::TextDelta(s)|DriverEvent::ReasoningDelta(s)) if s.len()<32*1024)
            {
                let Ok(next) = receiver.recv_deadline(deadline) else {
                    break;
                };
                match (batch.last_mut(), next) {
                    (Some(DriverEvent::TextDelta(text)), DriverEvent::TextDelta(next))
                    | (
                        Some(DriverEvent::ReasoningDelta(text)),
                        DriverEvent::ReasoningDelta(next),
                    ) => text.push_str(&next),
                    (_, next) => {
                        batch.push(next);
                        break;
                    }
                }
                if Instant::now() >= deadline {
                    break;
                }
            }
            // Many children can interleave tiny deltas. Commit them together
            // without reordering different children or waiting past the first
            // non-output frame. A queued-prompt wake owns its exact backlog.
            if before_wake.is_none() {
                batch_child_output(&receiver, &mut batch, deadline);
            }
            let first_text =
                timing.awaiting_text && batch.iter().any(|e| timing.first_text(Some(e)));
            let gated = Instant::now();
            let gate = tasks.gate(id);
            let _guard = gate.write();
            let gate_wait = gated.elapsed();
            if tasks.driver(id, rid).is_none() || sink.next_cursor().is_none() {
                return;
            }
            let mut submission = None;
            if batch.iter().any(|event| {
                !matches!(
                    event,
                    DriverEvent::PlanUsageUpdated(_)
                        | DriverEvent::BackgroundWork(_)
                        | DriverEvent::ComputerUseUpdated(_)
                )
            }) && let Some(seed) = tasks.seeds.lock().get_mut(&id)
            {
                seed.last_active = Instant::now();
                submission = seed.submitted;
            }
            let mut children = Vec::new();
            let computer_use = tasks.computer_runtime(id);
            for event in &mut batch {
                // Some providers attach the same capture to the JS result.
                // Keep these bytes out of the transcript and replay journal.
                if computer_use && let DriverEvent::RichActivity(item) = event {
                    item.image_urls.clear();
                    if item
                        .output
                        .as_deref()
                        .is_some_and(|text| text.contains("data:image/"))
                    {
                        item.output = None;
                    }
                }
                if computer_use
                    && matches!(
                        event,
                        DriverEvent::TurnFinished { .. } | DriverEvent::ProcessExited
                    )
                    && let Some(driver) = tasks.driver(id, rid)
                {
                    driver.cancel_computer_use();
                }
                let cancelled = matches!(
                    event,
                    DriverEvent::TurnFinished { .. } | DriverEvent::ProcessExited
                ) && tasks.cancelling.lock().contains(&id);
                if let Some(record) =
                    timing.observe(event, provider, id, rid, submission, cancelled)
                {
                    if !cancelled
                        && (matches!(
                            event,
                            DriverEvent::Error(_)
                                | DriverEvent::TurnFinished { success: false, .. }
                        ) || record.cause == Some("turn_interrupted"))
                    {
                        record.error();
                    } else {
                        record.emit();
                    }
                }
                match event {
                    DriverEvent::BackgroundWork(work) => {
                        let mut registry = tasks.background.lock();
                        let state = registry.entry(id).or_default();
                        state.generation = generation;
                        state.observe(work, &mut children);
                    }
                    DriverEvent::TurnParked | DriverEvent::TurnFinished { .. } => {
                        if let Some(state) = tasks.background.lock().get_mut(&id) {
                            state.settle_foreground(
                                !matches!(event, DriverEvent::TurnFinished { success: false, .. }),
                                &mut children,
                            );
                        }
                    }
                    DriverEvent::ProcessExited => {
                        tasks.background.lock().remove(&id);
                    }
                    _ => {}
                }
            }
            if provider == ProviderKind::Codex {
                // Poll only while process snapshots can change. One timer
                // per active runtime, regardless of the number of clients.
                if batch
                    .iter()
                    .any(|e| matches!(e, DriverEvent::BackgroundWork(_)))
                {
                    let live = tasks.background.lock().get(&id).is_some_and(|state| {
                        state
                            .live
                            .iter()
                            .any(|key| key.kind != crate::model::BackgroundWorkKind::Subagent)
                    });
                    if polling != live {
                        polling = live;
                        refresh = if live {
                            crossbeam_channel::tick(Duration::from_secs(5))
                        } else {
                            crossbeam_channel::never()
                        };
                    }
                }
                if batch.iter().any(|e| {
                    matches!(
                        e,
                        DriverEvent::Connected { .. } | DriverEvent::TurnFinished { .. }
                    )
                }) && let Some(driver) = tasks.driver(id, rid)
                {
                    driver.refresh_background_work();
                }
            }
            let mut durable = Vec::new();
            let mut outputs = Vec::new();
            let mut stage = "write_subagents";
            let result = (|| -> anyhow::Result<()> {
                // Persist before fan-out, under the same session gate as
                // attach and history reads. Never hold the registry over I/O.
                tasks
                    .task_store
                    .write_subagents(id, rid, generation, children)?;
                for mut event in batch {
                    stage = "commit_batch";
                    // A running CLI can outlive a change of account. Do not
                    // merge or fan out stale quota on the new instance.
                    if let DriverEvent::PlanUsageUpdated(plan) = event {
                        let source = tasks
                            .seeds
                            .lock()
                            .get(&id)
                            .and_then(|seed| seed.session.provider_instance_id.clone());
                        let Some(merged) =
                            quota.record_live_update(provider, plan, source.as_deref())
                        else {
                            continue;
                        };
                        event = DriverEvent::PlanUsageUpdated(merged);
                    }
                    if matches!(
                        event,
                        DriverEvent::PlanUsageUpdated(_)
                            | DriverEvent::BackgroundWork(_)
                            | DriverEvent::ComputerUseUpdated(_)
                    ) {
                        if !durable.is_empty() {
                            tasks.commit_durable(id, &sink, &mut durable, &mut outputs)?;
                            durable.clear();
                        }
                        stage = "publish_transient";
                        sink.send(event_to_wire(event)?)?;
                    } else {
                        if let DriverEvent::RequestResolved { request_id } = &event {
                            // A provider can withdraw an unanswered request. Uncover
                            // the previous request only if the visible one vanished.
                            if !durable.is_empty() {
                                tasks.commit_durable(id, &sink, &mut durable, &mut outputs)?;
                                durable.clear();
                            }
                            stage = "resolve_challenge";
                            tasks.resolve_challenge(id, &sink, request_id.clone(), None)?;
                        } else {
                            if let DriverEvent::RichActivity(item) = &mut event
                                && let Some(output) = ToolOutput::project(item)
                            {
                                outputs.push(output);
                            }
                            tasks.settle_steers(id, event, &mut durable);
                        }
                    }
                }
                if !durable.is_empty() {
                    tasks.commit_durable(id, &sink, &mut durable, &mut outputs)?;
                }
                Ok(())
            })();
            if let Err(error) = result {
                let mut event =
                    launcher_diagnostics::Event::scoped("provider.writer_failed", id, rid);
                event.provider = Some(provider.id());
                event.turn = submission.map(|(turn, _)| turn);
                event.operation = Some(stage);
                event.count = Some(receiver.len());
                event.wait_ms = Some(gate_wait.as_millis() as u64);
                event.elapsed_ms = Some(gated.elapsed().as_millis() as u64);
                event.classify_error_only(error.root_cause());
                event.error();
                // Stop taking events on storage failure. Dropping the receiver
                // closes the provider's output path instead of buffering forever.
                drop(receiver);
                tasks.fail_writer(id, rid);
                let _ = sink.send(WireDriverEvent::new(
                    "error",
                    Value::String(format!("session write interrupted: {error}")),
                ));
                let _ = sink.send(WireDriverEvent::new("processExited", Value::Null));
                return;
            }
            if first_text && let Some((turn, started)) = submission {
                let mut metric =
                    launcher_diagnostics::Event::scoped("provider.first_text_committed", id, rid);
                metric.provider = Some(provider.id());
                metric.turn = Some(turn);
                metric.wait_ms = Some(gate_wait.as_millis() as u64);
                metric.stage_ms =
                    Some(gated.elapsed().saturating_sub(gate_wait).as_millis() as u64);
                metric.elapsed_ms = Some(started.elapsed().as_millis() as u64);
                metric.count = Some(receiver.len());
                metric.emit();
            }
            let completed = match durable.last() {
                Some(DriverEvent::TurnFinished { success, .. }) => {
                    before_wake = None;
                    Some(*success)
                }
                Some(DriverEvent::ProcessExited) => {
                    tasks.retire_runtime(id, rid);
                    return;
                }
                Some(DriverEvent::TurnStarted) => {
                    waiting_for_owner = false;
                    before_wake = None;
                    None
                }
                _ if owner_check => Some(true),
                _ => None,
            };
            if let Some(success) = completed {
                waiting_for_owner = success
                    && tasks
                        .resume_queue(id, rid, &sink, owner_check)
                        .unwrap_or_else(|error| {
                            let mut event = launcher_diagnostics::Event::scoped(
                                "provider.queue_resume_failed",
                                id,
                                rid,
                            );
                            event.provider = Some(provider.id());
                            event.classify_error_only(error.root_cause());
                            event.error();
                            let _ = sink.send(WireDriverEvent::new(
                                "error",
                                Value::String(format!("could not finalize task: {error}")),
                            ));
                            false
                        });
            }
        }
    }
}

#[cfg(test)]
mod provider_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::DriverControl;
    use std::fs;
    #[derive(Default)]
    struct Provider {
        responses: AtomicUsize,
        cancellations: AtomicUsize,
    }
    impl DriverControl for Provider {
        fn prompt(&self, _: String) {
            panic!("must not send a new prompt")
        }
        fn respond(&self, _: String, _: String) {
            self.responses.fetch_add(1, Ordering::SeqCst);
        }
        fn cancel(&self) {
            self.cancellations.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn late_queue_wake_cannot_overtake_exit_or_starve_on_background_frames() {
        let (tx, rx) = crossbeam_channel::bounded(4);
        tx.send(DriverEvent::AutoTitleUpdated(Some("title".into())))
            .unwrap();
        tx.send(DriverEvent::ProcessExited).unwrap();
        let mut remaining = Some(rx.len());
        assert!(matches!(
            before_queue_wake(&rx, &mut remaining),
            (Some(DriverEvent::AutoTitleUpdated(_)), false)
        ));
        assert!(matches!(
            before_queue_wake(&rx, &mut remaining),
            (Some(DriverEvent::ProcessExited), false)
        ));
        drop(tx);
        assert!(matches!(
            before_queue_wake(&rx, &mut remaining),
            (Some(DriverEvent::ProcessExited), _)
        ));

        let (tx, rx) = crossbeam_channel::bounded(4);
        let send = || {
            tx.send(DriverEvent::AutoTitleUpdated(Some("busy".into())))
                .unwrap()
        };
        send();
        let mut remaining = Some(rx.len());
        send();
        assert!(!before_queue_wake(&rx, &mut remaining).1);
        send();
        assert!(before_queue_wake(&rx, &mut remaining).1);
    }

    #[test]
    fn late_queue_wake_belongs_only_to_the_worker_that_completed_the_turn() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("launcher-queue-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        let backend = LauncherBackend::new(
            DaemonSettingsStore::open(root.join("settings.json"))?,
            StateStore::daemon(root.join("app.db")),
        )?;
        let tasks = &backend.tasks;
        let id = Uuid::new_v4();
        let turn = Uuid::new_v4();
        let options = DriverStartOptions {
            binary: PathBuf::new(),
            cwd: root.clone(),
            mode: Default::default(),
            model: None,
            reasoning_effort: None,
            service_tier: None,
            context_window: None,
            agent_preset: None,
            computer_use_enabled: false,
            provider_cursor: None,
        };
        let original = tasks.seed(id, ProviderKind::Codex, &options);
        tasks.seeds.lock().get_mut(&id).unwrap().completed_turn = Some(turn);
        tasks.wake_queue(id, Uuid::new_v4());
        assert!(original.is_empty());
        tasks.wake_queue(id, turn);
        original.try_recv()?;
        let replacement = tasks.seed(id, ProviderKind::Codex, &options);
        tasks.wake_queue(id, turn);
        assert!(replacement.is_empty());
        drop(backend);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn a_batch_waiting_for_another_writer_allows_reconnects() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("launcher-gates-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        let backend = LauncherBackend::new(
            DaemonSettingsStore::open(root.join("settings.json"))?,
            StateStore::daemon(root.join("app.db")),
        )?;
        let tasks = &backend.tasks;
        let mut sessions = (0..2)
            .map(|_| AgentSession::new(Uuid::new_v4(), ProviderKind::Codex))
            .collect::<Vec<_>>();
        sessions.sort_by_key(|s| s.id);
        let first = tasks.gate(sessions[0].id);
        let second = tasks.gate(sessions[1].id);
        let request = Request {
            request_id: Uuid::new_v4(),
            session_id: Uuid::nil(),
            runtime_id: Uuid::nil(),
            command: Command::SaveTaskState {
                projects: vec![],
                live_session_ids: vec![],
                compact_ack: None,
                sessions,
            },
        };
        std::thread::scope(|scope| {
            let reservation = second.upgradable_read();
            scope.spawn(|| {
                tasks.with_session_access(request, |_| {
                    assert!(first.try_read().is_none());
                    assert!(second.try_read().is_none());
                });
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while first.try_upgradable_read().is_some() {
                assert!(
                    Instant::now() < deadline,
                    "save did not reserve the first session"
                );
                std::thread::yield_now();
            }
            assert!(first.try_read().is_some());
            assert!(second.try_read().is_some());
            assert!(first.try_write().is_none());
            drop(reservation);
        });
        drop(backend);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn retired_runtime_ids_survive_restart_without_blocking_maintenance() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("launcher-generation-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        let open = || {
            LauncherBackend::new(
                DaemonSettingsStore::open(root.join("settings.json"))?,
                StateStore::daemon(root.join("app.db")),
            )
        };
        let id = Uuid::new_v4();
        let rid = Uuid::new_v4();
        let first = open()?;
        first.tasks.task_store.reserve_runtime(id, rid)?;
        drop(first);
        let next = open()?;
        assert!(next.tasks.task_store.reserve_runtime(id, rid).is_err());
        next.tasks.task_store.reserve_runtime(id, Uuid::new_v4())?;
        assert_eq!(next.tasks.task_store.operation_blockers()?, (0, 0));
        drop(next);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn managed_stops_target_one_turn_and_retire_computer_without_a_preview() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("launcher-cua-stop-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        let backend = LauncherBackend::new(
            DaemonSettingsStore::open(root.join("settings.json"))?,
            StateStore::daemon(root.join("app.db")),
        )?;
        let tasks = &backend.tasks;
        let provider = Arc::new(Provider::default());
        let rid = Uuid::new_v4();
        let project = Project::from_path(root.clone());
        let mut session = AgentSession::new(project.id, ProviderKind::Codex);
        let id = session.id;
        session.begin_turn("task");
        let turn_id = session.active_turn_id().unwrap();
        session.status = SessionStatus::Working;
        let mut options = DriverStartOptions {
            binary: PathBuf::new(),
            cwd: root.clone(),
            mode: Default::default(),
            model: None,
            reasoning_effort: None,
            service_tier: None,
            context_window: None,
            agent_preset: None,
            computer_use_enabled: true,
            provider_cursor: None,
        };
        let _wake = tasks.seed(id, ProviderKind::Codex, &options);
        tasks.set_workspace(
            id,
            project.id,
            session.workspace.clone(),
            runtime_start::WorkspaceIdentity::read(&root)?,
        );
        tasks.check_attachment(id, project.id, ProviderKind::Codex, &options)?;
        options.computer_use_enabled = false;
        assert!(
            tasks
                .check_attachment(id, project.id, ProviderKind::Codex, &options)
                .is_err()
        );
        tasks.task_store.update_sessions(
            &mut tasks.task_state.lock(),
            vec![project],
            vec![session],
            None,
        )?;
        tasks
            .sessions
            .lock()
            .insert(id, (rid, DriverHandle::from_control(provider.clone())));
        let sink = crate::server::fixture_sink(id, rid);
        assert!(tasks.check_restart(id, false).is_err());
        assert!(
            tasks
                .control(id, rid, Uuid::new_v4(), Command::Cancel, &sink)
                .is_err()
        );
        assert!(
            tasks
                .control(
                    id,
                    rid,
                    Uuid::new_v4(),
                    Command::CancelTurn {
                        turn_id: Uuid::new_v4(),
                    },
                    &sink
                )
                .is_err()
        );
        for command in [Command::Fork { turns_to_remove: 1 }, Command::CloseSession] {
            let request = Request {
                request_id: Uuid::new_v4(),
                session_id: id,
                runtime_id: rid,
                command,
            };
            assert!(
                backend
                    .execute_request(request, crate::server::fixture_sink(id, rid))
                    .is_err()
            );
        }
        assert_eq!(provider.cancellations.load(Ordering::SeqCst), 0);
        tasks.control(
            id,
            rid,
            Uuid::new_v4(),
            Command::CancelTurn { turn_id },
            &sink,
        )?;
        assert_eq!(provider.cancellations.load(Ordering::SeqCst), 1);
        assert!(tasks.driver(id, rid).is_none());
        assert!(
            tasks.task_state.lock().sessions[0]
                .active_turn_id()
                .is_none()
        );
        assert!(tasks.task_store.recover_operations()?.is_empty());
        drop(backend);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn challenge_and_cancellation_are_idempotent_and_lost_runtime_requires_review()
    -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("launcher-approval-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        let backend = LauncherBackend::new(
            DaemonSettingsStore::open(root.join("settings.json"))?,
            StateStore::daemon(root.join("app.db")),
        )?;
        let tasks = &backend.tasks;
        let provider = Arc::new(Provider::default());
        let rid = Uuid::new_v4();
        let project = Project::from_path(root.clone());
        let mut session = AgentSession::new(project.id, ProviderKind::Codex);
        let id = session.id;
        session.begin_turn("action");
        session.status = SessionStatus::Waiting;
        tasks.task_store.update_sessions(
            &mut tasks.task_state.lock(),
            vec![project],
            vec![session],
            None,
        )?;
        tasks
            .sessions
            .lock()
            .insert(id, (rid, DriverHandle::from_control(provider.clone())));
        tasks.challenges.lock().entry(id).or_default().insert(
            (false, "p".into()),
            SequencedEvent {
                session_id: id,
                runtime_id: rid,
                epoch: Uuid::new_v4(),
                sequence: 3,
                event: WireDriverEvent::new(
                    "permission",
                    json!({"requestId":"p","options":[{"id":"once"}]}),
                ),
            },
        );
        assert_eq!(tasks.pending_challenges(id)[0].sequence, 3);
        assert!(tasks.blockers().contains(&("waitingForInput", 1)));
        let reply = Command::Respond {
            request_id: "p".into(),
            option_id: "once".into(),
        };
        let sink = crate::server::fixture_sink(id, rid);
        for _ in 0..2 {
            tasks.control(id, rid, Uuid::nil(), reply.clone(), &sink)?;
        }
        assert!(
            tasks
                .control(id, rid, Uuid::new_v4(), reply, &sink)
                .is_err()
        );
        assert_eq!(provider.responses.load(Ordering::SeqCst), 1);
        assert!(tasks.pending_challenges(id).is_empty());
        assert!(tasks.blockers().contains(&("activeTurns", 1)));
        let op = Uuid::new_v4();
        for _ in 0..2 {
            tasks.control(id, rid, op, Command::Cancel, &sink)?;
        }
        assert_eq!(provider.cancellations.load(Ordering::SeqCst), 1);
        tasks.interrupt_active(id)?;
        assert!(tasks.blockers().contains(&("needsReview", 2)));
        assert!(tasks.control(id, rid, op, Command::Cancel, &sink).is_err());
        assert_eq!(provider.cancellations.load(Ordering::SeqCst), 1);
        tasks.retire_runtime(id, Uuid::new_v4());
        assert!(tasks.driver(id, rid).is_some());
        tasks.retire_runtime(id, rid);
        assert!(tasks.driver(id, rid).is_none());
        drop(backend);
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn failed_writer_retires_dead_runtime_and_requires_durable_settlement() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("launcher-writer-failure-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        let backend = LauncherBackend::new(
            DaemonSettingsStore::open(root.join("settings.json"))?,
            StateStore::daemon(root.join("app.db")),
        )?;
        let tasks = &backend.tasks;
        let provider = Arc::new(Provider::default());
        let rid = Uuid::new_v4();
        let project = Project::from_path(root.clone());
        let mut session = AgentSession::new(project.id, ProviderKind::Codex);
        let id = session.id;
        session.begin_turn("action");
        tasks.task_store.update_sessions(
            &mut tasks.task_state.lock(),
            vec![project],
            vec![session],
            None,
        )?;
        tasks
            .sessions
            .lock()
            .insert(id, (rid, DriverHandle::from_control(provider.clone())));
        let db = rusqlite::Connection::open(root.join("app.db"))?;
        db.execute_batch("CREATE TRIGGER fail_write BEFORE INSERT ON session_events BEGIN SELECT RAISE(ABORT,'disk unavailable'); END;")?;
        tasks.fail_writer(id, rid);
        assert_eq!(provider.cancellations.load(Ordering::SeqCst), 1);
        assert!(tasks.driver(id, rid).is_none());
        assert!(tasks.blockers().contains(&("pendingWrites", 1)));
        assert!(tasks.settle_stalled(id, None).is_err());
        db.execute_batch("DROP TRIGGER fail_write")?;
        tasks.settle_stalled(id, Some(Uuid::new_v4()))?;
        assert!(tasks.blockers().contains(&("pendingWrites", 1)));
        tasks.settle_stalled(id, Some(rid))?;
        assert!(tasks.blockers().contains(&("pendingWrites", 0)));
        assert!(
            tasks.task_state.lock().sessions[0]
                .active_turn_id()
                .is_none()
        );
        drop(db);
        drop(backend);
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
