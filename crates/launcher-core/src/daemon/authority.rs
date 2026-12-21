//! A per-session gate orders provider frames with commands and client saves.
//! No socket subscription owns a session. Workers hold a Weak between events
//! so the provider channel cannot create a cycle with the owning backend.
use super::*;
use crate::model::{BackgroundWorkEvent, BackgroundWorkKey, MessageRole, Project};
use crate::persistence::journal::{Change, Operation};
use launcher_protocol::SequencedEvent;
use parking_lot::{RwLock, RwLockUpgradableReadGuard};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct Seed {
    cwd: PathBuf,
    session: AgentSession,
    queue_changed: crossbeam_channel::Sender<()>,
    completed_turn: Option<Uuid>,
}

type Challenges = HashMap<(bool, String), SequencedEvent>;

pub(super) struct Authority {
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
    ) -> anyhow::Result<Self> {
        // A provider may have acted before a process died. Settle the display
        // without dispatching anything, and keep the operation for review.
        for id in store.recover_operations()? {
            if let Some(session) = state.sessions.iter().find(|s| s.id == id) {
                let mut session = session.clone();
                store.hydrate(&mut session)?;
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
            }
        }
        Ok(Self {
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
        let gate = (!request.session_id.is_nil()).then(|| self.gate(request.session_id));
        let _write = gate.as_ref().map(|g| g.write());
        run(request)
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
                session,
                queue_changed,
                completed_turn: None,
            },
        );
        wake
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
        if self.interrupt_active(id).is_err() {
            self.stalled.lock().insert(id, rid);
        }
    }

    /// Only an explicit close of the affected runtime or a fresh start
    /// may clear a failed write, after its interrupted status is durable.
    pub fn settle_stalled(&self, id: Uuid, rid: Option<Uuid>) -> anyhow::Result<()> {
        let stalled = self.stalled.lock().get(&id).copied();
        if stalled.is_some_and(|active| rid.is_none_or(|requested| requested == active)) {
            self.interrupt_active(id)?;
            self.stalled.lock().remove(&id);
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
        if self.task_store.discard_retired_queue(&mut session)? {
            bail!("a queued message was removed or duplicated; hydrate session before retry")
        }
        let mut queue_edited = !session.queued_messages.is_empty();
        if let Some(current) = state.sessions.iter_mut().find(|s| s.id == id) {
            self.task_store.hydrate(current)?;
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
    ) -> anyhow::Result<(ResponsePayload, Option<WireDriverEvent>)> {
        let key = if request_id.is_nil() {
            Operation::control_id(rid, &command)
        } else {
            request_id
        };
        let mut op = Operation::new(key, id, &command)?;
        if let Some(result) = self.task_store.replay_operation(&op)? {
            return Ok((result, None));
        }
        let driver = self
            .driver(id, rid)
            .context("the session runtime is no longer active")?;
        let challenge = match &command {
            Command::Respond { request_id, .. } => Some((false, request_id.clone())),
            Command::RespondUserInput { request_id, .. } => Some((true, request_id.clone())),
            _ => None,
        };
        if let Some(challenge) = &challenge
            && !self
                .challenges
                .lock()
                .get(&id)
                .is_some_and(|set| set.contains_key(challenge))
        {
            bail!("the provider challenge is no longer pending")
        }
        let cancelling = matches!(command, Command::Cancel);
        if challenge.is_some() || cancelling {
            op.turn_id = self
                .task_state
                .lock()
                .sessions
                .iter()
                .find(|s| s.id == id)
                .and_then(AgentSession::active_turn_id);
        }
        self.task_store.begin_external(&op)?;
        let mut reveal = None;
        let result = (|| -> anyhow::Result<_> {
            let response = handle_driver_command(&driver, command)?;
            if cancelling && op.turn_id.is_some() {
                self.cancelling.lock().insert(id);
            }
            if let Some(challenge) = challenge {
                let still_waiting = self
                    .challenges
                    .lock()
                    .get_mut(&id)
                    .is_some_and(|challenges| {
                        // Each client has one slot per kind of control.
                        // When the visible request is answered, bring the
                        // previous one back. A retry must not re-publish it.
                        if let Some(removed) = challenges.remove(&challenge)
                            && let Some(next) = challenges
                                .iter()
                                .filter(|(key, _)| key.0 == challenge.0)
                                .map(|(_, event)| event)
                                .max_by_key(|event| event.sequence)
                            && next.sequence < removed.sequence
                        {
                            reveal = Some(next.event.clone());
                        }
                        !challenges.is_empty()
                    });
                let mut state = self.task_state.lock();
                if let Some(s) = state.sessions.iter().find(|s| s.id == id) {
                    let mut session = s.clone();
                    if !still_waiting && session.status == SessionStatus::Waiting {
                        session.status = SessionStatus::Working;
                    }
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
                            kind: "inputSubmitted",
                            operation: None,
                            terminal: false,
                        }),
                    )?;
                }
            }
            Ok(response)
        })();
        self.task_store.finish_external(&op, result.as_ref().ok())?;
        Ok((result?, reveal))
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
        let mut operation = Operation::new(request_id, id, command)?;
        if let Some(result) = self.task_store.replay_operation(&operation)? {
            return Ok(result);
        }
        let Command::Prompt {
            prompt,
            turn_id,
            message_id,
        } = command
        else {
            unreachable!()
        };
        let driver = self
            .driver(id, rid)
            .context("the session runtime is no longer active")?;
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
        self.commit_batch(
            id,
            sink,
            &[DriverEvent::PromptSubmitted {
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
        driver.prompt(prompt.clone());
        Ok(ResponsePayload::Ack)
    }

    pub(super) fn commit_batch(
        &self,
        id: Uuid,
        sink: &EventSink,
        events: &[DriverEvent],
        op: Option<&Operation>,
    ) -> anyhow::Result<()> {
        let mut cursor = sink.next_cursor().context("runtime generation changed")?;
        cursor.sequence += events.len().saturating_sub(1) as u64;
        let wire = events
            .iter()
            .cloned()
            .map(event_to_wire)
            .collect::<anyhow::Result<Vec<_>>>()?;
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
        let mut completed_turn = None;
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
            let mut state = self.task_state.lock();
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
                if op.is_some()
                    && session.provider_cursor.is_none()
                    && let Some(seed) = self.seeds.lock().get(&id)
                {
                    session.provider_cursor = seed.session.provider_cursor.clone();
                }
                for event in events {
                    if !cancelled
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
                session.runtime_event_cursor = Some(cursor);
                Ok(())
            };
            if let Some(index) = state.sessions.iter().position(|s| s.id == id) {
                self.task_store
                    .apply_runtime(&mut state, index, &change, apply)?;
            } else {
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
                    drop(state);
                    for frame in wire {
                        sink.send(frame)?;
                    }
                    return Ok(());
                }
                let mut session = seed.session.clone();
                session.project_id =
                    if let Some(project) = projects.iter().find(|p| p.path == seed.cwd) {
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
        }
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
                DriverEvent::TurnFinished { .. } | DriverEvent::ProcessExited => {
                    // A replacement driver may publish a fresh cursor for a
                    // session whose last turn belonged to its predecessor.
                    if let Some(seed) = self.seeds.lock().get_mut(&id) {
                        seed.completed_turn = completed_turn;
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
        // An online v9 client drains its own queue. After it disconnects,
        // process pending provider frames before taking over the next prompt.
        let ready = provider_checked && sink.can_resume_queue();
        let (message_id, content) = {
            let state = self.task_state.lock();
            let Some(session) = state.sessions.iter().find(|s| s.id == id) else {
                return Ok(false);
            };
            let (Some(last), Some(message)) =
                (session.turns.last(), session.queued_messages.first())
            else {
                return Ok(false);
            };
            if last.status != crate::model::TurnStatus::Completed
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
            (message.id, message.content.clone())
        };
        self.submit(
            id,
            rid,
            message_id,
            &Command::Prompt {
                prompt: content,
                turn_id: Some(Uuid::new_v4()),
                message_id: Some(message_id),
            },
            sink,
        )?;
        Ok(false)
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
            while matches!(batch.last(),Some(DriverEvent::TextDelta(s)|DriverEvent::ReasoningDelta(s)) if s.len()<32*1024)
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
            let gate = tasks.gate(id);
            let _guard = gate.write();
            if tasks.driver(id, rid).is_none() || sink.next_cursor().is_none() {
                return;
            }
            let mut children = Vec::new();
            for event in &mut batch {
                if let Some(record) = timing.observe(event, provider, id, rid) {
                    record.emit();
                }
                match event {
                    DriverEvent::PlanUsageUpdated(plan) => {
                        if let Some(merged) = quota.record_live_update(provider, plan.clone()) {
                            *plan = merged;
                        }
                    }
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
            let mut durable = Vec::new();
            let result = (|| -> anyhow::Result<()> {
                // Persist before fan-out, under the same session gate as
                // attach and history reads. Never hold the registry over I/O.
                tasks
                    .task_store
                    .write_subagents(id, rid, generation, children)?;
                for event in batch {
                    if matches!(
                        event,
                        DriverEvent::PlanUsageUpdated(_)
                            | DriverEvent::BackgroundWork(_)
                            | DriverEvent::ComputerUseUpdated(_)
                    ) {
                        if !durable.is_empty() {
                            tasks.commit_batch(id, &sink, &durable, None)?;
                            durable.clear();
                        }
                        sink.send(event_to_wire(event)?)?;
                    } else {
                        durable.push(event);
                    }
                }
                if !durable.is_empty() {
                    tasks.commit_batch(id, &sink, &durable, None)?;
                }
                Ok(())
            })();
            if let Err(error) = result {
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
                event: WireDriverEvent::new("permission", json!({"requestId":"p"})),
            },
        );
        assert_eq!(tasks.pending_challenges(id)[0].sequence, 3);
        assert!(tasks.blockers().contains(&("waitingForInput", 1)));
        let reply = Command::Respond {
            request_id: "p".into(),
            option_id: "once".into(),
        };
        for _ in 0..2 {
            tasks.control(id, rid, Uuid::nil(), reply.clone())?;
        }
        assert!(tasks.control(id, rid, Uuid::new_v4(), reply).is_err());
        assert_eq!(provider.responses.load(Ordering::SeqCst), 1);
        assert!(tasks.pending_challenges(id).is_empty());
        assert!(tasks.blockers().contains(&("activeTurns", 1)));
        let op = Uuid::new_v4();
        for _ in 0..2 {
            tasks.control(id, rid, op, Command::Cancel)?;
        }
        assert_eq!(provider.cancellations.load(Ordering::SeqCst), 1);
        tasks.interrupt_active(id)?;
        assert!(tasks.blockers().contains(&("needsReview", 2)));
        assert!(tasks.control(id, rid, op, Command::Cancel).is_err());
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
