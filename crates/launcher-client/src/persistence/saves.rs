//! The desktop has one task writer. Coalesce edits *before* copying transcripts:
//! while a request is outstanding only the generations and save flags advance.
use super::*;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default)]
pub(super) struct DirtySessions {
    next: u64,
    versions: HashMap<Uuid, u64>,
}

impl DirtySessions {
    pub(super) fn insert(&mut self, id: Uuid) {
        self.next = self.next.wrapping_add(1);
        self.versions.insert(id, self.next);
    }

    fn acknowledge(&mut self, saved: &HashMap<Uuid, u64>) {
        self.versions
            .retain(|id, version| saved.get(id) != Some(version));
    }
}

#[derive(Default)]
struct PreferenceWriter {
    closing: AtomicBool,
    writer: Mutex<()>,
}

struct Preferences {
    settings: Option<(PathBuf, AppSettings)>,
    state: (PathBuf, AppState),
    writes: Arc<PreferenceWriter>,
}

impl Preferences {
    fn write(self) -> io::Result<()> {
        let _writer = self.writes.writer.lock();
        let current = || !self.writes.closing.load(Ordering::Acquire);
        if !current() {
            return Ok(());
        }
        let settings = match self.settings {
            Some((path, settings)) => write_json_if_current(&path, &settings, current),
            None => Ok(()),
        };
        // An older write stuck syncing app.json must never start publishing
        // stale state.json after the quit snapshot has been staged.
        if !current() {
            return settings;
        }
        settings.and(write_json_if_current(&self.state.0, &self.state.1, current))
    }

    fn finish(self) -> impl Future<Output = io::Result<()>> {
        // Don't serialize two sync_all calls inside GPUI's quit budget. Publish
        // complete restart candidates before waiting for a prior writer or
        // remote ACK. Dropping the quit future only stops waiting for them.
        self.writes.closing.store(true, Ordering::Release);
        let writes = self.writes.clone();
        let settings = quit_worker(move || match self.settings {
            Some((path, settings)) => finish_file(&path, &settings, &writes),
            None => Err(io::Error::other(
                "not overwriting unreadable desktop settings",
            )),
        });
        let window = quit_worker(move || finish_file(&self.state.0, &self.state.1, &self.writes));
        async move { settings.await.and(window.await) }
    }
}

fn finish_file(path: &Path, value: &impl Serialize, writes: &PreferenceWriter) -> io::Result<()> {
    let staged = path.with_extension("json.quit");
    write_quit_recovery(&staged, value)?;
    let _writer = writes.writer.lock();
    fs::rename(staged, path)
}

struct Patch {
    sessions: Vec<AgentSession>,
    generations: HashMap<Uuid, u64>,
    // Queued messages which must be observed in the final daemon response.
    confirm_queue: HashSet<(Uuid, Uuid)>,
}

impl Patch {
    fn capture(state: &PersistedState) -> Self {
        let mut generations = HashMap::with_capacity(state.dirty_sessions.versions.len());
        let mut sessions = Vec::with_capacity(state.dirty_sessions.versions.len());
        for session in &state.sessions {
            if let Some(version) = state.dirty_sessions.versions.get(&session.id) {
                generations.insert(session.id, *version);
                sessions.push(session.clone());
            }
        }
        Self {
            sessions,
            generations,
            confirm_queue: HashSet::new(),
        }
    }

    fn send(self, client: &crate::DaemonClient) -> io::Result<HashMap<Uuid, u64>> {
        let mut unconfirmed = self.confirm_queue;
        let compact = unconfirmed.is_empty()
            && client
                .daemon_info()
                .capabilities
                .iter()
                .any(|c| c == "compactTaskAck");
        let response = client
            .request(
                Uuid::nil(),
                Uuid::nil(),
                Command::SaveTaskState {
                    projects: Vec::new(),
                    // v9 merges individual sessions. Removal is a separate operation.
                    live_session_ids: Vec::new(),
                    sessions: self.sessions,
                    compact_ack: compact.then_some(true),
                },
            )
            .map_err(to_io_error)?;
        match response {
            ResponsePayload::Ack if compact => Ok(self.generations),
            ResponsePayload::TaskStateSaved { sessions } => {
                for session in sessions {
                    if unconfirmed.is_empty() {
                        break;
                    }
                    for item in session.queued_messages {
                        unconfirmed.remove(&(session.id, item.id));
                    }
                    // A queued prompt may already have become a user turn.
                    if !unconfirmed.is_empty() {
                        for message in session.messages {
                            if message.role == launcher_protocol::model::MessageRole::User {
                                unconfirmed.remove(&(session.id, message.id));
                            }
                        }
                    }
                }
                if !unconfirmed.is_empty() {
                    return Err(io::Error::other("queued messages missing from final save"));
                }
                Ok(self.generations)
            }
            _ => Err(io::Error::other("invalid task-save acknowledgement")),
        }
    }
}

struct Batch {
    client: crate::DaemonClient,
    preferences: Option<Preferences>,
    patch: Option<Patch>,
    removals: Vec<Uuid>,
}

#[derive(Default)]
struct Receipt {
    generations: HashMap<Uuid, u64>,
    removed: Vec<Uuid>,
    patch_failed: bool,
    preferences_failed: bool,
    error: Option<io::Error>,
}

impl Batch {
    fn execute(self, daemon: &DaemonSupervisor) -> Receipt {
        let mut receipt = Receipt::default();
        if let Some(prefs) = self.preferences
            && let Err(error) = prefs.write()
        {
            receipt.preferences_failed = true;
            receipt.error = Some(error);
        }
        if !self.client.same_connection(&daemon.client()) {
            receipt.patch_failed = self.patch.is_some();
            receipt.error = Some(io::Error::other("Host connection changed during task save"));
            return receipt;
        }
        for id in self.removals {
            match self.client.request(id, Uuid::nil(), Command::RemoveSession) {
                Ok(ResponsePayload::Ack) => receipt.removed.push(id),
                result => {
                    receipt.error = Some(result.err().map(to_io_error).unwrap_or_else(|| {
                        io::Error::other("invalid session-removal acknowledgement")
                    }));
                    break;
                }
            }
        }
        if let Some(patch) = self.patch {
            match patch.send(&self.client) {
                Ok(versions) => receipt.generations = versions,
                Err(error) => {
                    receipt.patch_failed = true;
                    receipt.error = Some(error);
                }
            }
        }
        receipt
    }
}

struct Job {
    batch: Batch,
    reply: smol::channel::Sender<Receipt>,
    wake: Option<smol::channel::Sender<()>>,
}

pub(super) struct SaveQueue {
    writer: crossbeam_channel::Sender<Job>,
    wake: Option<smol::channel::Sender<()>>,
    in_flight: Option<smol::channel::Receiver<Receipt>>,
    preferences: bool,
    preference_writes: Arc<PreferenceWriter>,
    tasks: bool,
    removals: HashSet<Uuid>,
    // A catalog read that started before our ACK may arrive after it. Keep
    // only the affected IDs until the next sufficiently recent catalog.
    committed: HashMap<Uuid, Instant>,
    retry_at: Option<Instant>,
    failures: u32,
}

impl SaveQueue {
    pub(super) fn new(daemon: DaemonSupervisor) -> Self {
        // The second slot is reserved for the final quit snapshot. Normal
        // operation never queues a second batch behind an unanswered request.
        let (writer, jobs) = crossbeam_channel::bounded::<Job>(2);
        if let Err(error) = std::thread::Builder::new()
            .name("launcher-task-writer".into())
            .spawn(move || {
                while let Ok(job) = jobs.recv() {
                    let _ = job.reply.try_send(job.batch.execute(&daemon));
                    if let Some(wake) = job.wake {
                        let _ = wake.try_send(());
                    }
                }
            })
        {
            launcher_diagnostics::failed("state.save_failed", &error);
        }
        Self {
            writer,
            wake: None,
            in_flight: None,
            preferences: false,
            preference_writes: Arc::default(),
            tasks: false,
            removals: HashSet::new(),
            committed: HashMap::new(),
            retry_at: None,
            failures: 0,
        }
    }

    fn submit(&self, batch: Batch) -> io::Result<smol::channel::Receiver<Receipt>> {
        let (reply, rx) = smol::channel::bounded(1);
        self.writer
            .try_send(Job {
                batch,
                reply,
                wake: self.wake.clone(),
            })
            .map_err(|_| io::Error::other("desktop task writer unavailable"))?;
        Ok(rx)
    }

    fn reconcile(&mut self, state: &mut PersistedState, receipt: Receipt) -> io::Result<()> {
        let now = Instant::now();
        state.dirty_sessions.acknowledge(&receipt.generations);
        for id in receipt
            .generations
            .into_keys()
            .chain(receipt.removed.iter().copied())
        {
            self.committed.insert(id, now);
        }
        for id in receipt.removed {
            self.removals.remove(&id);
            state.dirty_sessions.versions.remove(&id);
        }
        self.tasks |= receipt.patch_failed;
        self.preferences |= receipt.preferences_failed;
        if let Some(error) = receipt.error {
            self.retry_at = Some(now + Duration::from_secs(1 << self.failures.min(5)));
            self.failures = self.failures.saturating_add(1);
            return Err(error);
        }
        self.failures = 0;
        self.retry_at = None;
        Ok(())
    }
}

impl StateStore {
    pub fn set_save_wake(&mut self, wake: smol::channel::Sender<()>) {
        self.saves.wake = Some(wake);
    }

    pub fn save(&mut self, state: &PersistedState) -> io::Result<()> {
        self.saves.preferences = true;
        self.save_tasks(state)
    }

    pub fn save_tasks(&mut self, state: &PersistedState) -> io::Result<()> {
        self.saves.tasks = true;
        self.dispatch_save(state)?;
        if !self.task_state_loaded.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "task state was not loaded; waiting for the daemon catalog",
            ));
        }
        Ok(())
    }

    pub fn remove_session(&mut self, id: Uuid) -> io::Result<()> {
        self.saves.removals.insert(id);
        if let Some(wake) = &self.saves.wake {
            let _ = wake.try_send(());
        }
        Ok(())
    }

    fn capture_batch(&self, state: &PersistedState, preferences: bool, tasks: bool) -> Batch {
        let loaded = self.task_state_loaded.load(Ordering::Acquire);
        Batch {
            client: self.daemon.client(),
            preferences: preferences.then(|| Preferences {
                settings: (!self.settings_read_failed.load(Ordering::Acquire))
                    .then(|| (self.app_settings_path.clone(), state.app_settings())),
                state: (self.app_state_path.clone(), state.app_state()),
                writes: self.saves.preference_writes.clone(),
            }),
            // Projects use their own operations. Empty session saves would
            // wake the host after its final drain for a device-only change.
            patch: (tasks && loaded && !state.dirty_sessions.versions.is_empty())
                .then(|| Patch::capture(state))
                .filter(|patch| !patch.sessions.is_empty()),
            removals: if loaded {
                self.saves.removals.iter().copied().collect()
            } else {
                Vec::new()
            },
        }
    }

    fn dispatch_save(&mut self, state: &PersistedState) -> io::Result<()> {
        let queue = &self.saves;
        if queue.in_flight.is_some()
            || queue.retry_at.is_some_and(|at| at > Instant::now())
            || !(queue.preferences
                || (self.task_state_loaded.load(Ordering::Acquire)
                    && (queue.tasks || !queue.removals.is_empty())))
        {
            return Ok(());
        }
        let batch = self.capture_batch(state, queue.preferences, queue.tasks);
        let captured_tasks = self.task_state_loaded.load(Ordering::Acquire);
        if batch.patch.is_none() && batch.removals.is_empty() && batch.preferences.is_none() {
            if captured_tasks {
                self.saves.tasks = false;
            }
            self.saves.retry_at = None;
            return Ok(());
        }
        self.saves.in_flight = Some(self.saves.submit(batch)?);
        self.saves.retry_at = None;
        self.saves.preferences = false;
        if captured_tasks {
            self.saves.tasks = false;
        }
        Ok(())
    }

    pub fn poll_saves(&mut self, state: &mut PersistedState) -> io::Result<()> {
        if let Some(pending) = &self.saves.in_flight {
            match pending.try_recv() {
                Ok(receipt) => {
                    self.saves.in_flight = None;
                    self.saves.reconcile(state, receipt)?;
                }
                Err(smol::channel::TryRecvError::Empty) => return Ok(()),
                Err(smol::channel::TryRecvError::Closed) => {
                    self.saves.in_flight = None;
                    return Err(io::Error::other("desktop task writer stopped"));
                }
            }
        }
        self.dispatch_save(state)
    }

    pub fn pending_remote_save(&self, state: &PersistedState) -> bool {
        !state.dirty_sessions.versions.is_empty()
            || self.saves.in_flight.is_some()
            || self.saves.tasks
            || !self.saves.removals.is_empty()
    }

    pub fn save_retry_delay(&self) -> Option<Duration> {
        self.saves
            .retry_at
            .map(|at| at.saturating_duration_since(Instant::now()))
    }

    pub fn protect_catalog(
        &mut self,
        state: &PersistedState,
        started: Instant,
        reconnected: bool,
    ) -> HashSet<Uuid> {
        self.task_state_loaded.store(true, Ordering::Release);
        if reconnected {
            self.saves.retry_at = None;
        }
        self.saves.committed.retain(|_, ack| *ack >= started);
        state
            .dirty_sessions
            .versions
            .keys()
            .chain(self.saves.committed.keys())
            .chain(self.saves.removals.iter())
            .copied()
            .collect()
    }

    pub fn may_replace_session(&self, state: &PersistedState, id: Uuid, started: Instant) -> bool {
        !state.dirty_sessions.versions.contains_key(&id)
            && !self.saves.removals.contains(&id)
            && self
                .saves
                .committed
                .get(&id)
                .is_none_or(|ack| *ack < started)
    }

    /// The same writer runs the final snapshot behind any older request. The
    /// quit hook has a short deadline and never waits synchronously for RPC.
    pub fn flush_on_quit(
        &self,
        state: &PersistedState,
    ) -> impl Future<Output = io::Result<()>> + use<> {
        let saved = self.finish_saves(state);
        smol::future::race(saved, async {
            // Leave room inside GPUI's 200ms shutdown timeout.
            smol::Timer::after(Duration::from_millis(150)).await;
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "desktop save not acknowledged before quit",
            ))
        })
    }

    fn finish_saves(&self, state: &PersistedState) -> impl Future<Output = io::Result<()>> + use<> {
        let mut batch = self.capture_batch(state, true, true);
        let preferences = batch
            .preferences
            .take()
            .expect("requested final preferences")
            .finish();
        // A compact acknowledgement cannot prove individual queued messages
        // survived a merge. Require their IDs in the final host receipt.
        if let Some(patch) = &mut batch.patch {
            for session in &patch.sessions {
                patch
                    .confirm_queue
                    .extend(session.queued_messages.iter().map(|m| (session.id, m.id)));
            }
        }
        let submitted = self.saves.submit(batch);
        // Follow late acknowledgements even after the UI has stopped waiting.
        let (tx, done) = smol::channel::bounded(1);
        smol::spawn(async move {
            let receipt = match submitted {
                Ok(rx) => rx
                    .recv()
                    .await
                    .map_err(|_| io::Error::other("desktop task writer stopped")),
                Err(error) => Err(error),
            };
            let _ = tx.try_send(receipt.and_then(|r| r.error.map_or(Ok(()), Err)));
        })
        .detach();
        async move {
            let local = preferences.await;
            let remote = done
                .recv()
                .await
                .map_err(|_| io::Error::other("desktop task writer stopped"))?;
            local.and(remote)
        }
    }
}

#[cfg(test)]
mod tests;

#[test]
fn committed_stream_frames_neither_copy_history_nor_clear_local_changes() {
    let mut state = PersistedState::empty();
    let session = AgentSession::new(Uuid::new_v4(), crate::model::ProviderKind::Codex);
    let id = session.id;
    state.sessions.push(session);
    state
        .session_for_projection(id, true)
        .unwrap()
        .begin_turn("hello");
    assert!(Patch::capture(&state).sessions.is_empty());
    state.session_mut(id).unwrap().title = "rename".into();
    let patch = Patch::capture(&state);
    state.session_for_projection(id, true).unwrap();
    assert_eq!(Patch::capture(&state).generations, patch.generations);
    state.dirty_sessions.acknowledge(&patch.generations);
    state.session_for_projection(id, false).unwrap();
    assert_eq!(Patch::capture(&state).sessions.len(), 1);
}
