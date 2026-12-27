//! Desktop-owned preferences and RPC proxies for daemon-owned task state.

mod device;
mod draft_quit;
mod saves;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{Command, DaemonSettings, DaemonSupervisor, ResponsePayload};
use launcher_protocol::computer_use::ComputerAppGrant;
use launcher_protocol::identity::DATA_DIRECTORY_NAME;
use launcher_protocol::model::{
    AgentSession, Project, ProviderKind, ProviderResumeCursor, ProviderSessionHistory,
    ProviderSessionSummary, RuntimeMode,
};
use launcher_protocol::persistence::{ConditionalDraftChange, ExpectedDraft};

pub use device::*;
pub use launcher_protocol::persistence::{
    ComposerDraft, ComposerDraftAttachment, ComposerDraftChange, ComposerDraftKey,
    ComposerDraftTarget, ComposerDrafts, SessionMessageMatch,
};

const STATE_VERSION: u32 = 5;

fn default_computer_use_enabled() -> bool {
    false
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RememberedModelTraits {
    provider: ProviderKind,
    model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    service_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_window: Option<String>,
}

/// Drafts are persisted only after the daemon accepts them.
#[derive(Clone)]
pub struct ComposerDraftStore {
    daemon: DaemonSupervisor,
    save_state: Arc<Mutex<ComposerDraftSaveState>>,
}

#[derive(Default)]
struct ComposerDraftSaveState {
    snapshot: Arc<ComposerDrafts>,
    acknowledged: u64,
    requested: u64,
    writing: bool,
    pending: Option<(Arc<ComposerDrafts>, u64)>,
    unconfirmed: HashMap<ComposerDraftKey, Uuid>,
    // Only needed to reconcile a missing reply with a legacy daemon.
    last_attempt: Option<Arc<ComposerDrafts>>,
    // A conflicting draft is recoverable on the daemon host. Continue
    // updating its recovery file until the conflict clears.
    conflicts: HashMap<ComposerDraftKey, Uuid>,
    quit: Option<draft_quit::Quit>,
}

impl ComposerDraftSaveState {
    fn changes(&mut self, next: &ComposerDrafts) -> Vec<(ComposerDraftChange, Uuid)> {
        // A lost ACK can mean the daemon wrote the edit. Reuse its id even
        // if the editor has since reverted to our last confirmed value.
        let changed = draft_keys(next)
            .filter(|&key| self.snapshot.get(key) != next.get(key))
            .chain(draft_keys(&self.snapshot).filter(|&key| next.get(key).is_none()));
        for key in changed {
            self.unconfirmed.entry(key).or_insert_with(|| {
                self.conflicts
                    .get(&key)
                    .copied()
                    .unwrap_or_else(Uuid::new_v4)
            });
        }
        self.unconfirmed
            .iter()
            .map(|(&key, &id)| {
                let change = ComposerDraftChange {
                    target: key.into(),
                    draft: next.get(key).cloned(),
                };
                (change, id)
            })
            .collect()
    }
}

impl ComposerDraftStore {
    pub fn remote(daemon: DaemonSupervisor) -> Self {
        Self {
            daemon,
            save_state: Arc::default(),
        }
    }

    pub fn saved_through(&self, generation: u64) -> bool {
        self.save_state
            .try_lock()
            .is_some_and(|state| state.acknowledged >= generation)
    }

    pub fn adopt_initial_drafts(&self, drafts: &ComposerDrafts) -> bool {
        let Some(mut state) = self.save_state.try_lock() else {
            return false;
        };
        if state.requested != 0 {
            return false;
        }
        state.snapshot = Arc::new(drafts.clone());
        true
    }

    pub fn load(&self) -> io::Result<ComposerDrafts> {
        let started_requested = self.save_state.lock().requested;
        match self
            .daemon
            .client()
            .request(Uuid::nil(), Uuid::nil(), Command::LoadComposerDrafts)
            .map_err(to_io_error)?
        {
            ResponsePayload::ComposerDrafts { mut drafts } => {
                let mut state = self.save_state.lock();
                if !state.writing
                    && state.requested == started_requested
                    && state.unconfirmed.is_empty()
                {
                    state.snapshot = Arc::new(drafts.clone());
                }
                drop(state);
                drafts.strip_pending_paths();
                Ok(drafts)
            }
            _ => Err(io::Error::other(
                "launcher-daemon returned an invalid composer-drafts response",
            )),
        }
    }

    /// A background caller either becomes the writer or replaces the single
    /// pending snapshot. No worker waits on another worker's RPC.
    pub fn save(&self, drafts: ComposerDrafts, generation: u64) -> io::Result<()> {
        self.submit(Arc::new(drafts), generation, None)
    }

    fn submit(
        &self,
        mut drafts: Arc<ComposerDrafts>,
        mut generation: u64,
        quit: Option<draft_quit::Quit>,
    ) -> io::Result<()> {
        // Keep the live editor and its undo stack intact. Only the daemon
        // snapshot used for persistence and compare-and-set is projected.
        Arc::make_mut(&mut drafts).strip_pending_paths();
        let mut state = self.save_state.lock();
        if generation < state.requested {
            return Ok(());
        }
        state.requested = generation;
        if let Some(quit) = quit {
            state.quit = Some(quit);
        }
        if state.writing {
            state.pending = Some((drafts, generation));
            return Ok(());
        }
        state.writing = true;
        let mut new_conflict = false;
        loop {
            let prior = state.unconfirmed.clone();
            let changes = state.changes(&drafts);
            let baseline = state.snapshot.clone();
            let last_attempt = state.last_attempt.clone();
            let recovering = changes
                .iter()
                .any(|(change, _)| state.conflicts.contains_key(&change.target.into()));
            drop(state);
            let response =
                self.send_changes(&baseline, changes, last_attempt.as_deref(), recovering);
            state = self.save_state.lock();
            let result = match response {
                Ok(conflicts) => {
                    state.last_attempt = None;
                    // Accepted edits were committed. Conflicting text was
                    // saved separately on the daemon, so an unrelated edit
                    // should never retry this stale change.
                    let attempted = std::mem::take(&mut state.unconfirmed);
                    // Notify once while continued typing updates the same
                    // recovery file, instead of replacing the toast per edit.
                    new_conflict |= conflicts.iter().any(|&target| {
                        !state
                            .conflicts
                            .contains_key(&ComposerDraftKey::from(target))
                    });
                    for key in attempted.keys() {
                        state.conflicts.remove(key);
                    }
                    for target in conflicts {
                        let key = ComposerDraftKey::from(target);
                        if let Some(&id) = attempted.get(&key)
                            && drafts.get(key).is_some()
                        {
                            state.conflicts.insert(key, id);
                        }
                    }
                    state.snapshot = drafts;
                    state.acknowledged = generation;
                    Ok(())
                }
                Err(error) => {
                    if error.is::<crate::client::MissingReply>() {
                        state.last_attempt = Some(drafts);
                    } else {
                        // Definite refusals (including local send errors) did
                        // not commit. Retain only older ambiguous attempts.
                        state.unconfirmed = prior;
                    }
                    Err(to_io_error(error))
                }
            };
            if let Some(next) = state.pending.take() {
                (drafts, generation) = next;
                continue;
            }
            state.writing = false;
            let result = result.and_then(|()| {
                if new_conflict {
                    Err(io::Error::other(launcher_protocol::i18n::translate(
                        "errors.draft_conflict",
                    )))
                } else {
                    Ok(())
                }
            });
            if let Some(quit) = state.quit.take() {
                drop(state);
                quit.complete(result);
                return Ok(());
            }
            return result;
        }
    }

    fn send_changes(
        &self,
        baseline: &ComposerDrafts,
        mut changes: Vec<(ComposerDraftChange, Uuid)>,
        last_attempt: Option<&ComposerDrafts>,
        recovering: bool,
    ) -> anyhow::Result<Vec<ComposerDraftTarget>> {
        if changes.is_empty() {
            return Ok(Vec::new());
        }
        let client = self.daemon.client();
        let guarded = client
            .daemon_info()
            .capabilities
            .iter()
            .any(|c| c == "conditionalDrafts");
        let command = if guarded {
            let mut edits = Vec::with_capacity(changes.len());
            for (change, write_id) in changes {
                let key = change.target.into();
                let expected = baseline
                    .get(key)
                    .map(ComposerDraft::version)
                    .transpose()?
                    .map(ExpectedDraft::Version);
                edits.push(ConditionalDraftChange {
                    change,
                    expected,
                    write_id,
                });
            }
            Command::CompareComposerDraftChanges { changes: edits }
        } else {
            anyhow::ensure!(
                !recovering,
                "Reconnect to a daemon that supports draft recovery"
            );
            if let Some(attempted) = last_attempt {
                // An older daemon cannot check receipts. Refuse to replay a
                // deletion over a third value after a disconnect. A failed
                // read isn't an attempt to write this new snapshot.
                let ResponsePayload::ComposerDrafts { drafts } = client
                    .request(Uuid::nil(), Uuid::nil(), Command::LoadComposerDrafts)
                    .map_err(to_io_error)?
                else {
                    anyhow::bail!("Invalid draft response");
                };
                changes.retain(|(change, _)| {
                    drafts.get(change.target.into()) != change.draft.as_ref()
                });
                for (change, _) in &changes {
                    let key = change.target.into();
                    let current = drafts.get(key);
                    anyhow::ensure!(
                        current == baseline.get(key) || current == attempted.get(key),
                        "Draft changed on another client"
                    );
                }
                if changes.is_empty() {
                    return Ok(Vec::new());
                }
            }
            Command::ApplyComposerDraftChanges {
                changes: changes.into_iter().map(|(change, _)| change).collect(),
            }
        };
        match client.request(Uuid::nil(), Uuid::nil(), command)? {
            ResponsePayload::Ack => Ok(Vec::new()),
            ResponsePayload::DraftConflicts { targets } if guarded => Ok(targets),
            _ => Err(crate::client::MissingReply(
                "launcher-daemon returned an invalid composer-drafts save response".into(),
            )
            .into()),
        }
    }
}

fn draft_keys(drafts: &ComposerDrafts) -> impl Iterator<Item = ComposerDraftKey> {
    drafts
        .new_sessions
        .keys()
        .copied()
        .map(ComposerDraftKey::NewSession)
        .chain(
            drafts
                .sessions
                .keys()
                .copied()
                .map(ComposerDraftKey::Session),
        )
}

/// Start immediately, outside the blocking pool that may itself be waiting
/// on the daemon. Dropping the GPUI waiter must not cancel a local save.
fn quit_worker<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> impl Future<Output = io::Result<T>> + 'static {
    let (tx, rx) = smol::channel::bounded(1);
    let started = std::thread::Builder::new()
        .name("launcher-quit-save".into())
        .spawn(move || {
            let _ = tx.try_send(work());
        });
    async move {
        started?;
        rx.recv()
            .await
            .map_err(|_| io::Error::other("quit writer stopped"))?
    }
}

/// One host's task catalog, workspace flags and provider settings.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PersistedState {
    pub version: u32,
    pub projects: Vec<Project>,
    pub sessions: Vec<AgentSession>,
    pub selected_project: Option<Uuid>,
    pub selected_session: Option<Uuid>,
    pub last_provider: ProviderKind,
    #[serde(default)]
    pub last_runtime_mode: RuntimeMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_service_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_context_window: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remembered_model_traits: Vec<RememberedModelTraits>,
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    pub unread_sessions: HashSet<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_repositories: Vec<PathBuf>,
    #[serde(default = "default_computer_use_enabled")]
    pub computer_use_enabled: bool,
    #[serde(default)]
    pub computer_use_allowed_apps: Vec<ComputerAppGrant>,
    #[serde(default)]
    pub disabled_providers: Vec<ProviderKind>,
    #[serde(default)]
    pub provider_binary_overrides: HashMap<ProviderKind, String>,
    #[serde(skip)]
    daemon_settings_extra: BTreeMap<String, serde_json::Value>,
    #[serde(skip)]
    dirty_sessions: saves::DirtySessions,
}

impl PersistedState {
    pub fn session_mut(&mut self, id: Uuid) -> Option<&mut AgentSession> {
        let session = self.sessions.iter_mut().find(|session| session.id == id)?;
        self.dirty_sessions.insert(id);
        Some(session)
    }

    /// A daemon-committed delta must not make unrelated settings saves
    /// copy a long transcript, nor supersede an unsaved local edit.
    pub fn session_for_projection(
        &mut self,
        id: Uuid,
        authoritative: bool,
    ) -> Option<&mut AgentSession> {
        if authoritative {
            self.sessions.iter_mut().find(|s| s.id == id)
        } else {
            self.session_mut(id)
        }
    }

    pub fn mark_session_dirty(&mut self, id: Uuid) {
        self.dirty_sessions.insert(id);
    }

    pub fn push_session(&mut self, session: AgentSession) {
        self.dirty_sessions.insert(session.id);
        self.sessions.push(session);
    }

    pub fn empty() -> Self {
        Self {
            version: STATE_VERSION,
            projects: Vec::new(),
            sessions: Vec::new(),
            selected_project: None,
            selected_session: None,
            last_provider: ProviderKind::Codex,
            last_runtime_mode: RuntimeMode::default(),
            last_model: None,
            last_reasoning_effort: None,
            last_service_tier: None,
            last_context_window: None,
            remembered_model_traits: Vec::new(),
            unread_sessions: HashSet::new(),
            pinned_repositories: Vec::new(),
            computer_use_enabled: false,
            computer_use_allowed_apps: Vec::new(),
            disabled_providers: Vec::new(),
            provider_binary_overrides: HashMap::new(),
            daemon_settings_extra: BTreeMap::new(),
            dirty_sessions: saves::DirtySessions::default(),
        }
    }

    pub fn fresh(cwd: PathBuf) -> Self {
        let project = Project::from_path(cwd);
        let session = AgentSession::new(project.id, ProviderKind::Codex);
        Self {
            selected_project: Some(project.id),
            selected_session: Some(session.id),
            projects: vec![project],
            sessions: vec![session],
            ..Self::empty()
        }
    }

    pub fn new_session(&self, project_id: Uuid, provider: ProviderKind) -> AgentSession {
        let mut session = AgentSession::new(project_id, provider);
        session.runtime_mode = self.last_runtime_mode;
        if provider == self.last_provider {
            session.model.clone_from(&self.last_model);
            session
                .reasoning_effort
                .clone_from(&self.last_reasoning_effort);
            session.service_tier.clone_from(&self.last_service_tier);
            session.context_window.clone_from(&self.last_context_window);
        }
        session
    }

    pub fn remember_model_traits(
        &mut self,
        provider: ProviderKind,
        model: &str,
        reasoning_effort: Option<String>,
        service_tier: Option<String>,
        context_window: Option<String>,
    ) {
        let existing = self
            .remembered_model_traits
            .iter()
            .position(|traits| traits.provider == provider && traits.model == model);
        if reasoning_effort.is_none() && service_tier.is_none() && context_window.is_none() {
            if let Some(index) = existing {
                self.remembered_model_traits.remove(index);
            }
            return;
        }
        if let Some(index) = existing {
            let traits = &mut self.remembered_model_traits[index];
            traits.reasoning_effort = reasoning_effort;
            traits.service_tier = service_tier;
            traits.context_window = context_window;
        } else {
            self.remembered_model_traits.push(RememberedModelTraits {
                provider,
                model: model.to_owned(),
                reasoning_effort,
                service_tier,
                context_window,
            });
        }
    }

    pub fn model_traits_for(
        &self,
        provider: ProviderKind,
        model: &str,
    ) -> (Option<String>, Option<String>, Option<String>) {
        self.remembered_model_traits
            .iter()
            .find(|traits| traits.provider == provider && traits.model == model)
            .map(|traits| {
                (
                    traits.reasoning_effort.clone(),
                    traits.service_tier.clone(),
                    traits.context_window.clone(),
                )
            })
            .unwrap_or_default()
    }

    /// Navigation never changes under another device. Workspace flags, on
    /// the other hand, belong to the host and are merged one member at a time.
    pub fn update_workspace_flags(&mut self) -> bool {
        let mut unread: Vec<_> = self.persistable_unread_sessions().into_iter().collect();
        unread.sort_unstable();
        let mut changed = false;
        for (name, value) in [
            (
                "workspace_pins",
                serde_json::json!(self.pinned_repositories),
            ),
            ("workspace_unread", serde_json::json!(unread)),
        ] {
            let current = self.daemon_settings_extra.get(name);
            if current == Some(&value) || (current.is_none() && value == serde_json::json!([])) {
                continue;
            }
            self.daemon_settings_extra.insert(name.into(), value);
            changed = true;
        }
        changed
    }

    pub fn daemon_settings(&self) -> DaemonSettings {
        DaemonSettings {
            computer_use_enabled: self.computer_use_enabled,
            computer_use_allowed_apps: self.computer_use_allowed_apps.clone(),
            disabled_providers: self.disabled_providers.clone(),
            provider_binary_overrides: self.provider_binary_overrides.clone(),
            extra: self.daemon_settings_extra.clone(),
        }
    }

    pub fn apply_daemon_settings(&mut self, settings: DaemonSettings) {
        // Computer Use is experimental, so a release build must not let a
        // setting written by a development build leave this client believing
        // it is on.
        self.computer_use_enabled =
            crate::computer_use::resolve_enabled(settings.computer_use_enabled);
        self.computer_use_allowed_apps = settings.computer_use_allowed_apps;
        self.disabled_providers = settings.disabled_providers;
        self.provider_binary_overrides = settings.provider_binary_overrides;
        // A catalog refresh replaces the host's complete settings. Missing
        // keys must clear previous flags so they cannot be re-published.
        self.pinned_repositories = settings
            .extra
            .get("workspace_pins")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default();
        self.unread_sessions = settings
            .extra
            .get("workspace_unread")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default();
        self.daemon_settings_extra = settings.extra;
    }

    fn persistable_unread_sessions(&self) -> HashSet<Uuid> {
        if self.unread_sessions.is_empty() {
            return HashSet::new();
        }
        self.sessions
            .iter()
            .filter(|session| self.unread_sessions.contains(&session.id) && session.has_started())
            .map(|session| session.id)
            .collect()
    }

    fn ensure_runtime_session(&mut self) {
        if self
            .selected_session
            .is_some_and(|selected| self.sessions.iter().any(|session| session.id == selected))
        {
            return;
        }
        self.selected_session = None;
        let Some(project_id) = self
            .selected_project
            .filter(|selected| self.projects.iter().any(|project| project.id == *selected))
        else {
            return;
        };
        let session = self.new_session(project_id, self.last_provider);
        self.selected_session = Some(session.id);
        self.sessions.push(session);
    }

    fn migrate_loaded(&mut self) {
        for session in &mut self.sessions {
            let before = (
                session.turns.len(),
                session.last_reply_at,
                session.provider_cursor.is_some(),
            );
            session.migrate_legacy_state();
            session.backfill_last_reply_at();
            if before
                != (
                    session.turns.len(),
                    session.last_reply_at,
                    session.provider_cursor.is_some(),
                )
            {
                self.dirty_sessions.insert(session.id);
            }
        }
        self.version = STATE_VERSION;
        normalize_computer_app_grants(&mut self.computer_use_allowed_apps);
        self.backfill_remembered_selection();
    }

    fn backfill_remembered_selection(&mut self) {
        let Some(session) = self
            .selected_session
            .and_then(|selected| self.sessions.iter().find(|session| session.id == selected))
            .cloned()
        else {
            return;
        };
        if self.last_model.is_none() {
            self.last_model = session.model;
        }
        if self.last_reasoning_effort.is_none() {
            self.last_reasoning_effort = session.reasoning_effort;
        }
        if self.last_service_tier.is_none() {
            self.last_service_tier = session.service_tier;
        }
        if self.last_context_window.is_none() {
            self.last_context_window = session.context_window;
        }
    }
}

fn default_data_directory() -> PathBuf {
    if cfg!(debug_assertions) {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")))
            .join("temp")
    } else {
        dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(DATA_DIRECTORY_NAME)
    }
}

fn configuration_directory() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".launcher")
}

pub(crate) fn default_app_settings_path() -> PathBuf {
    if cfg!(debug_assertions) {
        default_data_directory().join("app.json")
    } else {
        configuration_directory().join("app.json")
    }
}

/// Address bindings contain only canonical service URLs and public UUIDs.
/// Keep them outside app.json so ordinary preference saves cannot overwrite
/// a concurrently established identity. Called only by background workers.
pub(crate) fn service_binding(
    address: &str,
    observed: Option<Uuid>,
) -> Result<Option<Uuid>, crate::ProbeError> {
    let url = crate::client::probe_url(address)?;
    let path = default_service_bindings_path();
    service_binding_at(&path, url.as_str(), observed)
}

pub(crate) fn default_service_bindings_path() -> PathBuf {
    default_app_settings_path().with_file_name("remote-instances.json")
}

pub(crate) fn clear_service_binding_at(path: &Path, address: &str) -> Result<(), crate::ProbeError> {
    let url = crate::client::probe_url(address)?;
    let _lock = lock_bindings_file(path)?;
    let mut bindings = read_bindings(path)?;
    if bindings.remove(url.as_str()).is_some() {
        write_json_atomically(path, &bindings).map_err(|_| crate::ProbeError::InvalidResponse)?;
    }
    Ok(())
}

fn lock_bindings_file(path: &Path) -> Result<fs::File, crate::ProbeError> {
    use crate::ProbeError;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|_| ProbeError::InvalidResponse)?;
    }
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(path.with_extension("lock"))
        .map_err(|_| ProbeError::InvalidResponse)?;
    file.lock().map_err(|_| ProbeError::InvalidResponse)?;
    Ok(file)
}

fn read_bindings(path: &Path) -> Result<BTreeMap<String, Uuid>, crate::ProbeError> {
    use crate::ProbeError;
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| ProbeError::InvalidResponse),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(_) => Err(ProbeError::InvalidResponse),
    }
}

fn service_binding_at(
    path: &Path,
    address: &str,
    observed: Option<Uuid>,
) -> Result<Option<Uuid>, crate::ProbeError> {
    use crate::ProbeError;
    let _lock = lock_bindings_file(path)?;
    let mut bindings = read_bindings(path)?;
    match (bindings.get(address).copied(), observed) {
        (Some(saved), Some(id)) if saved != id => Err(ProbeError::InstanceMismatch),
        (None, Some(id)) => {
            bindings.insert(address.to_owned(), id);
            write_json_atomically(path, &bindings).map_err(|_| ProbeError::InvalidResponse)?;
            Ok(Some(id))
        }
        (saved, _) => Ok(saved),
    }
}

/// One host's RPC-backed task store. It has no local persistence paths.
pub struct StateStore {
    daemon: DaemonSupervisor,
    remote_default_cwd: Mutex<Option<PathBuf>>,
    host_home: Mutex<Option<PathBuf>>,
    /// A task snapshot may only be written after this client has successfully
    /// loaded the daemon's authoritative state. Falling back to an empty UI
    /// after a transient RPC failure must never turn the next ordinary save
    /// into a destructive replacement of the daemon database.
    task_state_loaded: AtomicBool,
    saves: saves::SaveQueue,
}

impl StateStore {
    pub fn remote(daemon: DaemonSupervisor) -> Self {
        Self {
            saves: saves::SaveQueue::new(daemon.clone()),
            daemon,
            remote_default_cwd: Mutex::new(None),
            host_home: Mutex::new(None),
            task_state_loaded: AtomicBool::new(false),
        }
    }

    pub fn session_message_search(
        client: crate::DaemonClient,
        query: String,
        limit: usize,
    ) -> impl FnOnce() -> io::Result<Vec<SessionMessageMatch>> + Send + 'static {
        move || match client
            .request(
                Uuid::nil(),
                Uuid::nil(),
                Command::SearchSessionMessages { query, limit },
            )
            .map_err(to_io_error)?
        {
            ResponsePayload::SessionMessageMatches { matches } => Ok(matches),
            _ => Err(io::Error::other(
                "launcher-daemon returned an invalid message-search response",
            )),
        }
    }

    pub fn provider_sessions(
        client: crate::DaemonClient,
        provider: ProviderKind,
        limit: usize,
    ) -> impl FnOnce() -> io::Result<Vec<ProviderSessionSummary>> + Send + 'static {
        move || match client
            .request(
                Uuid::nil(),
                Uuid::nil(),
                Command::ListProviderSessions { provider, limit },
            )
            .map_err(to_io_error)?
        {
            ResponsePayload::ProviderSessions { sessions } => Ok(sessions),
            _ => Err(io::Error::other(
                "launcher-daemon returned an invalid provider-session response",
            )),
        }
    }

    pub fn provider_session_history(
        client: crate::DaemonClient,
        cursor: ProviderResumeCursor,
        cwd: PathBuf,
    ) -> impl FnOnce() -> io::Result<ProviderSessionHistory> + Send + 'static {
        move || match client
            .request(
                Uuid::nil(),
                Uuid::nil(),
                Command::LoadProviderSession { cursor, cwd },
            )
            .map_err(to_io_error)?
        {
            ResponsePayload::ProviderSessionHistory { history } => Ok(history),
            _ => Err(io::Error::other(
                "launcher-daemon returned an invalid provider-session history response",
            )),
        }
    }

    pub fn load_or_fresh(&self) -> PersistedState {
        let mut state = match self.load().inspect_err(|error| {
            launcher_diagnostics::failed("state.load_fallback", error);
        }) {
            Ok(state) => {
                self.task_state_loaded.store(true, Ordering::Release);
                state
            }
            // No project may be synthesized from the desktop's cwd while
            // the host is unreachable. Keep saves fenced until catalog sync.
            Err(_) => return PersistedState::empty(),
        };
        if state.projects.is_empty()
            && let Some(cwd) = self.remote_default_cwd.lock().clone()
            && cwd.parent().is_some()
            && let Ok(project) =
                crate::WorkspaceClient::new(self.daemon.client()).ensure_project(cwd)
        {
            let session = state.new_session(project.id, state.last_provider);
            state.selected_project = Some(project.id);
            state.selected_session = Some(session.id);
            state.projects.push(project);
            state.push_session(session);
        }
        state.ensure_runtime_session();
        if let Some(selected) = state.selected_session
            && let Some(session) = state
                .sessions
                .iter_mut()
                .find(|session| session.id == selected)
        {
            if let Err(error) = self.hydrate(session) {
                launcher_diagnostics::failed("state.hydrate_failed", &error);
            }
        }
        state
    }

    pub fn host_home(&self) -> Option<PathBuf> {
        self.host_home.lock().clone()
    }

    pub fn load(&self) -> io::Result<PersistedState> {
        let (projects, mut sessions, default_cwd) = match self
            .daemon
            .client()
            .request(Uuid::nil(), Uuid::nil(), Command::LoadTaskState)
            .map_err(to_io_error)?
        {
            ResponsePayload::TaskState {
                projects,
                sessions,
                default_cwd,
                projectless_root,
                home_directory,
            } => {
                let mut projects = projects;
                launcher_protocol::projectless::classify_legacy(
                    &mut projects,
                    projectless_root.as_deref(),
                );
                *self.host_home.lock() = home_directory;
                (projects, sessions, default_cwd)
            }
            _ => {
                return Err(io::Error::other(
                    "launcher-daemon returned an invalid task-state response",
                ));
            }
        };
        restore_task_state_skeletons(&mut sessions);
        *self.remote_default_cwd.lock() = Some(default_cwd);
        let mut state = PersistedState::empty();
        state.projects = projects;
        state.sessions = sessions;
        state.migrate_loaded();
        Ok(state)
    }

    pub fn hydrate(&self, session: &mut AgentSession) -> io::Result<()> {
        if session.detail_loaded {
            return Ok(());
        }
        match hydrate_session(&self.daemon, session.id)? {
            Some(stored) => {
                *session = stored;
                Ok(())
            }
            None => {
                session.detail_loaded = true;
                Ok(())
            }
        }
    }
}

/// Fetches one daemon-owned session. Remote image materialization is kept
/// separate so presentation code can show the transcript before large blobs
/// finish crossing the daemon boundary.
pub fn hydrate_session(
    daemon: &DaemonSupervisor,
    session_id: Uuid,
) -> io::Result<Option<AgentSession>> {
    hydrate_session_from(&daemon.client(), session_id)
}

/// Use the exact connection that requested this view, even if a supervisor
/// has since reconnected and installed a replacement.
pub fn hydrate_session_from(
    client: &crate::DaemonClient,
    session_id: Uuid,
) -> io::Result<Option<AgentSession>> {
    match client
        .request(
            Uuid::nil(),
            Uuid::nil(),
            Command::HydrateSession { session_id },
        )
        .map_err(to_io_error)?
    {
        ResponsePayload::Session { session } => Ok(session),
        _ => Err(io::Error::other(
            "launcher-daemon returned an invalid session-hydration response",
        )),
    }
}

pub(crate) fn write_json_atomically(path: &Path, value: &impl Serialize) -> io::Result<()> {
    write_json_if_current(path, value, || true)
}

fn write_json_if_current(
    path: &Path,
    value: &impl Serialize,
    current: impl FnOnce() -> bool,
) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_vec_pretty(value).map_err(to_io_error)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state.json");
    let temporary = path.with_file_name(format!(".{file_name}.{}.tmp", Uuid::new_v4().simple()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&temporary)?;
    file.write_all(&data)?;
    file.sync_all()?;
    // A slow older preference write can acquire a later mtime than the
    // final snapshot. Never let it look like a subsequent user edit.
    if !current() {
        drop(file);
        return fs::remove_file(temporary);
    }
    fs::rename(&temporary, path)?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// Leave room inside GPUI's 200 ms shutdown timeout. Writers begin
/// immediately and can finish even if the caller drops this future.
fn with_quit_deadline(
    saved: impl Future<Output = io::Result<()>>,
) -> impl Future<Output = io::Result<()>> {
    let deadline = smol::Timer::after(std::time::Duration::from_millis(150));
    smol::future::race(saved, async move {
        deadline.await;
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "desktop save not acknowledged before quit",
        ))
    })
}

fn restore_task_state_skeletons(sessions: &mut [AgentSession]) {
    for session in sessions {
        session.detail_loaded = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_binding_survives_restart_and_rejects_a_different_host() {
        let path = std::env::temp_dir().join(format!("launcher-bindings-{}.json", Uuid::new_v4()));
        let address = "wss://launcher.example/v1";
        let first = Uuid::new_v4();
        assert_eq!(service_binding_at(&path, address, None), Ok(None));
        assert_eq!(
            service_binding_at(&path, address, Some(first)),
            Ok(Some(first))
        );
        assert_eq!(
            service_binding_at(&path, address, Some(Uuid::new_v4())),
            Err(crate::ProbeError::InstanceMismatch)
        );
        assert_eq!(service_binding_at(&path, address, None), Ok(Some(first)));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn new_tasks_inherit_the_remembered_access_mode() {
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.last_runtime_mode = RuntimeMode::Ask;

        let session = state.new_session(state.projects[0].id, ProviderKind::OpenCode);

        assert_eq!(session.runtime_mode, RuntimeMode::Ask);
    }

    #[test]
    fn host_state_contains_no_device_preferences_and_clears_removed_flags() {
        let mut state = PersistedState::empty();
        let mut settings = DaemonSettings::default();
        settings
            .extra
            .insert("workspace_pins".into(), serde_json::json!(["repo"]));
        let id = Uuid::new_v4();
        settings
            .extra
            .insert("workspace_unread".into(), serde_json::json!([id]));
        state.apply_daemon_settings(settings);
        assert!(state.unread_sessions.contains(&id));
        assert_eq!(state.pinned_repositories, [PathBuf::from("repo")]);
        state.apply_daemon_settings(DaemonSettings::default());
        assert!(state.unread_sessions.is_empty());
        assert!(state.pinned_repositories.is_empty());
        assert!(!state.update_workspace_flags());
        let json = serde_json::to_value(state).unwrap();
        for name in [
            "theme",
            "language",
            "window_state",
            "sidebar_width",
            "daemon_exposure",
            "favorite_models",
        ] {
            assert!(json.get(name).is_none());
        }
    }

    #[test]
    fn daemon_task_state_becomes_list_only_after_crossing_the_client_boundary() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        session.detail_loaded = false;
        assert!(
            session.has_started(),
            "a stored skeleton is visible history"
        );

        let encoded = serde_json::to_vec(&ResponsePayload::TaskState {
            projects: Vec::new(),
            sessions: vec![session],
            default_cwd: PathBuf::from("/daemon/project"),
            projectless_root: None,
            home_directory: None,
        })
        .unwrap();
        let ResponsePayload::TaskState { mut sessions, .. } =
            serde_json::from_slice(&encoded).unwrap()
        else {
            panic!("task state response changed shape");
        };

        assert!(
            !sessions[0].detail_loaded && sessions[0].has_started(),
            "serde preserves the skeleton marker across the daemon wire"
        );
        // Older daemons omitted `detail_loaded`; restore_task_state_skeletons
        // still defends against that legacy payload shape.
        sessions[0].detail_loaded = true;
        restore_task_state_skeletons(&mut sessions);
        assert!(!sessions[0].detail_loaded);
        assert!(sessions[0].has_started());
    }
}

/// Reads one daemon-owned binary payload. Clients decide how to present the
/// bytes; this transport layer deliberately creates no client-side files.
pub fn read_remote_reference(
    reference: &str,
    daemon_path: Option<&Path>,
    daemon: &DaemonSupervisor,
) -> Option<Vec<u8>> {
    read_remote_reference_from(reference, daemon_path, &daemon.client())
}

/// A view that caches the result binds both its fetch and its receipt to
/// one authenticated socket, even if its supervisor reconnects mid-read.
pub fn read_remote_reference_from(
    reference: &str,
    daemon_path: Option<&Path>,
    client: &crate::DaemonClient,
) -> Option<Vec<u8>> {
    let command = if launcher_protocol::blob::is_reference(reference) {
        Command::ReadBlob {
            reference: reference.to_owned(),
        }
    } else if reference.starts_with(launcher_protocol::attachments::ATTACHMENT_SCHEME) {
        let path = daemon_path?;
        Command::ReadAttachment {
            reference: reference.to_owned(),
            path: path.to_owned(),
        }
    } else {
        return None;
    };
    let Ok(ResponsePayload::BlobData { bytes }) = client.request(Uuid::nil(), Uuid::nil(), command)
    else {
        return None;
    };
    Some(bytes)
}

fn normalize_computer_app_grants(grants: &mut Vec<ComputerAppGrant>) {
    let mut seen_bundle_ids = HashSet::new();
    grants.retain(|grant| {
        !grant.bundle_id.trim().is_empty() && seen_bundle_ids.insert(grant.bundle_id.clone())
    });
}

fn to_io_error(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}
