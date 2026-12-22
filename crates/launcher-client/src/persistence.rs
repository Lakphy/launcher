//! Desktop-owned preferences and RPC proxies for daemon-owned task state.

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

use crate::{Command, DaemonExposureSettings, DaemonSettings, DaemonSupervisor, ResponsePayload};
use launcher_protocol::computer_use::ComputerAppGrant;
use launcher_protocol::i18n::AppLanguage;
use launcher_protocol::identity::DATA_DIRECTORY_NAME;
use launcher_protocol::model::{
    AgentSession, FavoriteModel, Project, ProviderKind, ProviderResumeCursor,
    ProviderSessionHistory, ProviderSessionSummary, RuntimeMode,
};
use launcher_protocol::persistence::{ConditionalDraftChange, ExpectedDraft};
use launcher_protocol::theme::ThemePreference;

pub use launcher_protocol::persistence::{
    ComposerDraft, ComposerDraftAttachment, ComposerDraftChange, ComposerDraftKey,
    ComposerDraftTarget, ComposerDrafts, SessionMessageMatch,
};

const STATE_VERSION: u32 = 5;
const APP_STATE_VERSION: u32 = 1;

pub const DEFAULT_SIDEBAR_WIDTH: f32 = 252.0;
pub const DEFAULT_RIGHT_PANEL_WIDTH: f32 = 460.0;

/// How the desktop groups task history in the sidebar.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarGrouping {
    Project,
    #[default]
    Updated,
}

/// Direction of task history inside the sidebar's current grouping.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarOrdering {
    #[default]
    Newest,
    Oldest,
}

fn default_sidebar_visibility() -> bool {
    true
}

fn default_right_panel_visibility() -> bool {
    false
}

fn default_computer_use_enabled() -> bool {
    false
}

fn default_ui_font_size() -> f32 {
    DEFAULT_UI_FONT_SIZE
}

fn default_code_font_size() -> f32 {
    DEFAULT_CODE_FONT_SIZE
}

fn default_render_math() -> bool {
    true
}

fn default_provider() -> ProviderKind {
    ProviderKind::Codex
}

fn default_sidebar_width() -> f32 {
    DEFAULT_SIDEBAR_WIDTH
}

fn default_right_panel_width() -> f32 {
    DEFAULT_RIGHT_PANEL_WIDTH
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

/// The daemon owns drafts. Only an unacknowledged final save to a managed
/// local daemon can leave a private, manually recoverable copy on the desktop.
#[derive(Clone)]
pub struct ComposerDraftStore {
    daemon: DaemonSupervisor,
    recovery_directory: Option<PathBuf>,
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
            recovery_directory: (!daemon.is_remote())
                .then(|| StateStore::default_path().with_file_name("draft-recovery")),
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
        match self
            .daemon
            .client()
            .request(Uuid::nil(), Uuid::nil(), Command::LoadComposerDrafts)
            .map_err(to_io_error)?
        {
            ResponsePayload::ComposerDrafts { drafts } => {
                self.save_state.lock().snapshot = Arc::new(drafts.clone());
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
        let mut state = self.save_state.lock();
        if generation < state.requested {
            return Ok(());
        }
        state.requested = generation;
        if let Some(mut quit) = quit {
            quit.start_recovery(self, &state, drafts.clone(), generation);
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
                // Conflict replies also confirm the host saved the text.
                let saved = state.acknowledged >= generation;
                drop(state);
                quit.complete(result, saved);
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

/// A quit recovery copy must be visible even if GPUI ends the process while
/// sync_all is still waiting on disk. Only publish a complete, private file.
/// This protects a normal process exit, not a power loss before the sync.
fn write_quit_recovery(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let data = serde_json::to_vec_pretty(value).map_err(to_io_error)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_file_name(format!(".{}.tmp", Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&temporary)?;
    if let Err(error) = file
        .write_all(&data)
        .and_then(|_| fs::rename(&temporary, path))
    {
        drop(file);
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    file.sync_all()
}

/// Last observed main-window frame in logical pixels. GPUI window bounds are
/// relative to the display the window sits on, so the frame only means
/// something together with `display` — the stable display UUID (Zed persists
/// the same pair; display *ids* renumber across reboots and replugs). While
/// the window is maximized or fullscreen these bounds keep the floating frame
/// the window returns to, not the screen-filling one.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct PersistedWindowState {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub maximized: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<Uuid>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct AppSettings {
    pub favorite_models: Vec<FavoriteModel>,
    pub theme: ThemePreference,
    pub language: AppLanguage,
    /// Base text size for the interface, in pixels: chrome and prose are
    /// authored against the 14px default and scale from it. Hand-edited
    /// values are clamped when applied.
    pub ui_font_size: f32,
    /// Text size for code surfaces — the file editor, diffs, code blocks,
    /// and tool output — in pixels. Hand-edited values are clamped when
    /// applied.
    pub code_font_size: f32,
    pub render_math: bool,
    pub daemon_exposure: DaemonExposureSettings,
    /// Preferred target of the header's "open project in app" control, by
    /// catalog id. `None` — and an id no longer installed — fall back to the
    /// platform file manager.
    pub open_in_app: Option<String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            favorite_models: Vec::new(),
            theme: ThemePreference::System,
            language: AppLanguage::default(),
            ui_font_size: DEFAULT_UI_FONT_SIZE,
            code_font_size: DEFAULT_CODE_FONT_SIZE,
            render_math: true,
            daemon_exposure: DaemonExposureSettings::default(),
            open_in_app: None,
        }
    }
}

pub const DEFAULT_UI_FONT_SIZE: f32 = 14.0;
pub const DEFAULT_CODE_FONT_SIZE: f32 = 13.0;

/// Bounds a possibly hand-edited font size to something the layout survives.
fn sanitized_font_size(size: f32, fallback: f32) -> f32 {
    if size.is_finite() {
        size.clamp(9.0, 24.0)
    } else {
        fallback
    }
}

pub fn sanitized_ui_font_size(size: f32) -> f32 {
    sanitized_font_size(size, DEFAULT_UI_FONT_SIZE)
}

pub fn sanitized_code_font_size(size: f32) -> f32 {
    sanitized_font_size(size, DEFAULT_CODE_FONT_SIZE)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct AppState {
    app_state_version: u32,
    #[serde(default)]
    selected_project: Option<Uuid>,
    #[serde(default)]
    selected_session: Option<Uuid>,
    #[serde(default = "default_provider")]
    last_provider: ProviderKind,
    #[serde(default)]
    last_runtime_mode: RuntimeMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_service_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_context_window: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    remembered_model_traits: Vec<RememberedModelTraits>,
    #[serde(default = "default_sidebar_visibility")]
    sidebar_visible: bool,
    #[serde(default = "default_right_panel_visibility")]
    right_panel_visible: bool,
    #[serde(default = "default_sidebar_width")]
    sidebar_width: f32,
    #[serde(default)]
    sidebar_grouping: SidebarGrouping,
    #[serde(default)]
    sidebar_ordering: SidebarOrdering,
    #[serde(default = "default_right_panel_width")]
    right_panel_width: f32,
    /// Whether markdown files in the right panel open as a rendered preview
    /// instead of source. One global mode, not per file.
    #[serde(default)]
    markdown_preview: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window_state: Option<PersistedWindowState>,
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    unread_sessions: HashSet<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pinned_repositories: Vec<PathBuf>,
}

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
    #[serde(default)]
    pub favorite_models: Vec<FavoriteModel>,
    #[serde(default)]
    pub theme: ThemePreference,
    #[serde(default)]
    pub language: AppLanguage,
    #[serde(default = "default_ui_font_size")]
    pub ui_font_size: f32,
    #[serde(default = "default_code_font_size")]
    pub code_font_size: f32,
    #[serde(default = "default_render_math")]
    pub render_math: bool,
    #[serde(default)]
    pub daemon_exposure: DaemonExposureSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_in_app: Option<String>,
    #[serde(default = "default_sidebar_visibility")]
    pub sidebar_visible: bool,
    #[serde(default = "default_right_panel_visibility")]
    pub right_panel_visible: bool,
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: f32,
    #[serde(default)]
    pub sidebar_grouping: SidebarGrouping,
    #[serde(default)]
    pub sidebar_ordering: SidebarOrdering,
    #[serde(default = "default_right_panel_width")]
    pub right_panel_width: f32,
    /// Whether markdown files in the right panel open as a rendered preview
    /// instead of source. One global mode, not per file.
    #[serde(default)]
    pub markdown_preview: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_state: Option<PersistedWindowState>,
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
            favorite_models: Vec::new(),
            theme: ThemePreference::System,
            language: AppLanguage::default(),
            ui_font_size: DEFAULT_UI_FONT_SIZE,
            code_font_size: DEFAULT_CODE_FONT_SIZE,
            render_math: true,
            daemon_exposure: DaemonExposureSettings::default(),
            open_in_app: None,
            sidebar_visible: true,
            right_panel_visible: false,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            sidebar_grouping: SidebarGrouping::Updated,
            sidebar_ordering: SidebarOrdering::Newest,
            right_panel_width: DEFAULT_RIGHT_PANEL_WIDTH,
            markdown_preview: false,
            window_state: None,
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
        self.daemon_settings_extra = settings.extra;
    }

    fn app_settings(&self) -> AppSettings {
        AppSettings {
            favorite_models: self.favorite_models.clone(),
            theme: self.theme,
            language: self.language,
            ui_font_size: self.ui_font_size,
            code_font_size: self.code_font_size,
            render_math: self.render_math,
            daemon_exposure: self.daemon_exposure.clone(),
            open_in_app: self.open_in_app.clone(),
        }
    }

    fn app_state(&self) -> AppState {
        AppState {
            app_state_version: APP_STATE_VERSION,
            selected_project: self.selected_project,
            selected_session: self.persistable_selected_session(),
            last_provider: self.last_provider,
            last_runtime_mode: self.last_runtime_mode,
            last_model: self.last_model.clone(),
            last_reasoning_effort: self.last_reasoning_effort.clone(),
            last_service_tier: self.last_service_tier.clone(),
            last_context_window: self.last_context_window.clone(),
            remembered_model_traits: self.remembered_model_traits.clone(),
            sidebar_visible: self.sidebar_visible,
            right_panel_visible: self.right_panel_visible,
            sidebar_width: self.sidebar_width,
            sidebar_grouping: self.sidebar_grouping,
            sidebar_ordering: self.sidebar_ordering,
            right_panel_width: self.right_panel_width,
            markdown_preview: self.markdown_preview,
            window_state: self.window_state,
            unread_sessions: self.persistable_unread_sessions(),
            pinned_repositories: self.pinned_repositories.clone(),
        }
    }

    fn apply_app_settings(&mut self, settings: AppSettings) {
        self.favorite_models = settings.favorite_models;
        self.theme = settings.theme;
        self.language = settings.language;
        self.ui_font_size = sanitized_ui_font_size(settings.ui_font_size);
        self.code_font_size = sanitized_code_font_size(settings.code_font_size);
        self.render_math = settings.render_math;
        self.daemon_exposure = settings.daemon_exposure;
        self.open_in_app = settings.open_in_app;
    }

    fn apply_app_state(&mut self, app_state: AppState) {
        self.selected_project = app_state.selected_project;
        self.selected_session = app_state.selected_session;
        self.last_provider = app_state.last_provider;
        self.last_runtime_mode = app_state.last_runtime_mode;
        self.last_model = app_state.last_model;
        self.last_reasoning_effort = app_state.last_reasoning_effort;
        self.last_service_tier = app_state.last_service_tier;
        self.last_context_window = app_state.last_context_window;
        self.remembered_model_traits = app_state.remembered_model_traits;
        self.sidebar_visible = app_state.sidebar_visible;
        self.right_panel_visible = app_state.right_panel_visible;
        self.sidebar_width = app_state.sidebar_width;
        self.sidebar_grouping = app_state.sidebar_grouping;
        self.sidebar_ordering = app_state.sidebar_ordering;
        self.right_panel_width = app_state.right_panel_width;
        self.markdown_preview = app_state.markdown_preview;
        self.window_state = app_state.window_state;
        self.unread_sessions = app_state.unread_sessions;
        self.pinned_repositories = app_state.pinned_repositories;
    }

    fn persistable_unread_sessions(&self) -> HashSet<Uuid> {
        self.unread_sessions
            .iter()
            .copied()
            .filter(|id| {
                self.sessions
                    .iter()
                    .any(|session| session.id == *id && session.has_started())
            })
            .collect()
    }

    fn persistable_selected_session(&self) -> Option<Uuid> {
        self.selected_session.filter(|selected| {
            self.sessions
                .iter()
                .any(|session| session.id == *selected && session.has_started())
        })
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

fn configuration_directory() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".launcher")
}

fn default_app_settings_path() -> PathBuf {
    if cfg!(debug_assertions) {
        StateStore::default_path().with_file_name("app.json")
    } else {
        configuration_directory().join("app.json")
    }
}

fn default_app_state_path() -> PathBuf {
    StateStore::default_path().with_file_name("state.json")
}

/// Address bindings contain only canonical service URLs and public UUIDs.
/// Keep them outside app.json so ordinary preference saves cannot overwrite
/// a concurrently established identity. Called only by background workers.
pub(crate) fn service_binding(
    address: &str,
    observed: Option<Uuid>,
) -> Result<Option<Uuid>, crate::ProbeError> {
    static ACCESS: Mutex<()> = Mutex::new(());
    let url = crate::client::probe_url(address)?;
    let path = default_app_settings_path().with_file_name("remote-instances.json");
    let _guard = ACCESS.lock();
    service_binding_at(&path, url.as_str(), observed)
}

fn service_binding_at(
    path: &Path,
    address: &str,
    observed: Option<Uuid>,
) -> Result<Option<Uuid>, crate::ProbeError> {
    use crate::ProbeError;
    let mut bindings: BTreeMap<String, Uuid> = match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| ProbeError::InvalidResponse)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
        Err(_) => return Err(ProbeError::InvalidResponse),
    };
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

fn read_app_state_file(path: &Path) -> Option<AppState> {
    let bytes = fs::read(path)
        .inspect_err(|error| {
            if error.kind() != io::ErrorKind::NotFound {
                launcher_diagnostics::failed("state.read_failed", error);
            }
        })
        .ok()?;
    let app_state = serde_json::from_slice::<AppState>(&bytes)
        .inspect_err(|_| {
            launcher_diagnostics::Event::new("state.invalid_json").warn();
        })
        .ok()?;
    (app_state.app_state_version == APP_STATE_VERSION).then_some(app_state)
}

// A completed quit snapshot can outlive the process between publication
// and sync_all. Only restore complete, owned preference documents. Never
// replace a newer hand edit, follow a symbolic link or replay a task here.
fn recover_preference(path: &Path, valid: impl FnOnce(&[u8]) -> bool) -> io::Result<()> {
    let staged = path.with_extension("json.quit");
    let metadata = match fs::symlink_metadata(&staged) {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !valid(&fs::read(&staged)?) {
        launcher_diagnostics::Event::new("preferences.recovery_invalid").warn();
        return Ok(());
    }
    if let Ok(current) = fs::symlink_metadata(path) {
        if !current.is_file() {
            return Ok(());
        }
        if current.modified()? > metadata.modified()? {
            return fs::remove_file(staged);
        }
    }
    fs::rename(staged, path)?;
    launcher_diagnostics::Event::new("preferences.recovered").emit();
    Ok(())
}

fn load_app_state(path: &Path) -> Option<AppState> {
    if let Err(error) = recover_preference(path, |bytes| {
        serde_json::from_slice::<AppState>(bytes)
            .is_ok_and(|s| s.app_state_version == APP_STATE_VERSION)
    }) {
        launcher_diagnostics::failed("state.recovery_failed", &error);
    }
    read_app_state_file(path)
}

/// Read the last persisted window frame ahead of the full state load. The
/// main window opens before the daemon connection and `StateStore` exist, and
/// `WindowOptions` needs its frame at `open_window` time.
pub fn load_window_state() -> Option<PersistedWindowState> {
    load_app_state(&default_app_state_path())?.window_state
}

fn default_legacy_settings_paths() -> Vec<PathBuf> {
    if cfg!(debug_assertions) {
        vec![StateStore::default_path().with_file_name("settings.json")]
    } else {
        vec![configuration_directory().join("settings.json")]
    }
}

// Both structs have serde defaults. Deserializing alone would silently
// generate a new listener token for a partial document such as "{}".
fn has_saved_token(bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(bytes).is_ok_and(|value| {
        value
            .get("daemon_exposure")
            .and_then(|daemon| daemon.get("token"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|token| !token.trim().is_empty())
    })
}

fn read_app_settings_source(
    app_settings_path: &Path,
    legacy_settings_paths: &[PathBuf],
) -> io::Result<Option<(Vec<u8>, bool)>> {
    let recovered = recover_preference(app_settings_path, |bytes| {
        has_saved_token(bytes) && serde_json::from_slice::<AppSettings>(bytes).is_ok()
    });
    match fs::read(app_settings_path) {
        Ok(bytes) => {
            if let Err(error) = recovered {
                launcher_diagnostics::failed("settings.recovery_failed", &error);
            }
            return Ok(Some((bytes, true)));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => recovered?,
        Err(error) => return Err(error),
    }
    for path in legacy_settings_paths {
        match fs::read(path) {
            Ok(bytes) => return Ok(Some((bytes, false))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Load the app-owned launch settings before the managed daemon starts.
/// Missing settings are initialized immediately so its bearer token remains
/// stable between this process launch and the later UI state load.
pub fn load_or_create_app_settings() -> io::Result<AppSettings> {
    let path = default_app_settings_path();
    let source = read_app_settings_source(&path, &default_legacy_settings_paths())?;
    let loaded_from_primary = source.as_ref().is_some_and(|(_, primary)| *primary);
    let token_was_persisted = source
        .as_ref()
        .is_some_and(|(bytes, _)| has_saved_token(bytes));
    let mut settings: AppSettings = source
        .map(|(bytes, _)| serde_json::from_slice::<AppSettings>(&bytes).map_err(to_io_error))
        .transpose()?
        .unwrap_or_default();
    let generated_token = settings.daemon_exposure.ensure_token();
    if !loaded_from_primary || !token_was_persisted || generated_token {
        write_json_atomically(&path, &settings)?;
    }
    Ok(settings)
}

/// Desktop state store: app files stay local, task data crosses RPC.
pub struct StateStore {
    path: PathBuf,
    app_state_path: PathBuf,
    app_settings_path: PathBuf,
    legacy_settings_paths: Vec<PathBuf>,
    daemon: DaemonSupervisor,
    remote_default_cwd: Mutex<Option<PathBuf>>,
    /// A task snapshot may only be written after this client has successfully
    /// loaded the daemon's authoritative state. Falling back to an empty UI
    /// after a transient RPC failure must never turn the next ordinary save
    /// into a destructive replacement of the daemon database.
    task_state_loaded: AtomicBool,
    settings_read_failed: AtomicBool,
    saves: saves::SaveQueue,
}

impl StateStore {
    pub fn default_path() -> PathBuf {
        if cfg!(debug_assertions) {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(Path::parent)
                .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")))
                .join("temp")
                .join("app.db")
        } else {
            dirs::data_local_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join(DATA_DIRECTORY_NAME)
                .join("app.db")
        }
    }

    pub fn remote(daemon: DaemonSupervisor) -> Self {
        Self {
            app_state_path: default_app_state_path(),
            app_settings_path: default_app_settings_path(),
            legacy_settings_paths: default_legacy_settings_paths(),
            path: Self::default_path(),
            saves: saves::SaveQueue::new(daemon.clone()),
            daemon,
            remote_default_cwd: Mutex::new(None),
            task_state_loaded: AtomicBool::new(false),
            settings_read_failed: AtomicBool::new(false),
        }
    }

    pub fn session_message_search(
        &self,
        query: String,
        limit: usize,
    ) -> impl FnOnce() -> io::Result<Vec<SessionMessageMatch>> + Send + 'static {
        let daemon = self.daemon.clone();
        move || match daemon
            .client()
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
        &self,
        provider: ProviderKind,
        limit: usize,
    ) -> impl FnOnce() -> io::Result<Vec<ProviderSessionSummary>> + Send + 'static {
        let daemon = self.daemon.clone();
        move || match daemon
            .client()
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
        &self,
        cursor: ProviderResumeCursor,
        cwd: PathBuf,
    ) -> impl FnOnce() -> io::Result<ProviderSessionHistory> + Send + 'static {
        let daemon = self.daemon.clone();
        move || match daemon
            .client()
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

    /// Preserve local chrome and selection while the external host is offline.
    /// A placeholder must never create a project using the desktop's cwd.
    pub fn external_startup(&self) -> PersistedState {
        let mut state = PersistedState::empty();
        match self.read_app_settings() {
            Ok(Some(settings)) => state.apply_app_settings(settings),
            Ok(None) => {}
            Err(error) => {
                self.settings_read_failed.store(true, Ordering::Release);
                launcher_diagnostics::failed("settings.load_failed", &error);
            }
        }
        if let Some(selection) = load_app_state(&self.app_state_path) {
            state.apply_app_state(selection);
        }
        state
    }

    pub fn load_or_fresh(&self, cwd: PathBuf) -> PersistedState {
        let mut state = match self.load().inspect_err(|error| {
            launcher_diagnostics::failed("state.load_fallback", error);
        }) {
            Ok(state) => {
                self.task_state_loaded.store(true, Ordering::Release);
                state
            }
            Err(_) => {
                // A failed catalog request must not reset the local listener
                // token, window settings or preferences on the next save.
                let mut state = self.external_startup();
                if cwd.parent().is_some() {
                    let project = Project::from_path(cwd);
                    state.selected_project = Some(project.id);
                    state.projects.push(project);
                }
                state
            }
        };
        if state.projects.is_empty()
            && let Some(cwd) = self.remote_default_cwd.lock().clone()
            && cwd.parent().is_some()
        {
            let project = Project::from_path(cwd);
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
            } => {
                launcher_protocol::projectless::set_workspace_root(projectless_root);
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
        let app_settings_missing = !self.app_settings_path.is_file();
        if let Some(settings) = self.read_app_settings()? {
            state.apply_app_settings(settings);
        }
        let app_state = load_app_state(&self.app_state_path);
        let app_state_missing = app_state.is_none();
        if let Some(app_state) = app_state {
            state.apply_app_state(app_state);
        }
        state.migrate_loaded();
        if app_settings_missing && let Err(error) = self.write_app_settings(&state.app_settings()) {
            launcher_diagnostics::failed("settings.initialize_failed", &error);
        }
        if app_state_missing && let Err(error) = self.write_app_state(&state.app_state()) {
            launcher_diagnostics::failed("state.initialize_failed", &error);
        }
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

    pub fn blob_sweep(&self) -> impl FnOnce() + Send + 'static {
        let daemon = self.daemon.clone();
        move || {
            let _ = daemon
                .client()
                .request(Uuid::nil(), Uuid::nil(), Command::SweepBlobs);
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_app_settings(&self) -> io::Result<Option<AppSettings>> {
        let source =
            read_app_settings_source(&self.app_settings_path, &self.legacy_settings_paths)?;
        source
            .map(|(bytes, _)| serde_json::from_slice(&bytes).map_err(to_io_error))
            .transpose()
    }

    fn write_app_settings(&self, settings: &AppSettings) -> io::Result<()> {
        write_json_atomically(&self.app_settings_path, settings)
    }

    fn write_app_state(&self, state: &AppState) -> io::Result<()> {
        write_json_atomically(&self.app_state_path, state)
    }
}

/// Fetches one daemon-owned session. Remote image materialization is kept
/// separate so presentation code can show the transcript before large blobs
/// finish crossing the daemon boundary.
pub fn hydrate_session(
    daemon: &DaemonSupervisor,
    session_id: Uuid,
) -> io::Result<Option<AgentSession>> {
    match daemon
        .client()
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

fn write_json_atomically(path: &Path, value: &impl Serialize) -> io::Result<()> {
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
    let temporary = path.with_extension("json.tmp");
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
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

fn restore_task_state_skeletons(sessions: &mut [AgentSession]) {
    for session in sessions {
        session.detail_loaded = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn math_rendering_defaults_on_and_persists_as_an_app_preference() {
        let defaults: AppSettings = serde_json::from_str("{}").unwrap();
        assert!(defaults.render_math);
        let mut state = PersistedState::empty();
        assert!(state.render_math);
        state.render_math = false;
        let settings = serde_json::to_value(state.app_settings()).unwrap();
        assert_eq!(settings["render_math"], false);
        assert!(
            serde_json::to_value(state.app_state())
                .unwrap()
                .get("render_math")
                .is_none()
        );
        let mut restored = PersistedState::empty();
        restored.apply_app_settings(serde_json::from_value(settings).unwrap());
        assert!(!restored.render_math);
    }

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
    fn desktop_settings_paths_are_build_specific() {
        let app_settings_path = default_app_settings_path();
        let legacy_settings_paths = default_legacy_settings_paths();

        #[cfg(debug_assertions)]
        {
            let state_path = StateStore::default_path();
            assert_eq!(app_settings_path, state_path.with_file_name("app.json"));
            assert_eq!(
                legacy_settings_paths,
                [state_path.with_file_name("settings.json")]
            );
        }

        #[cfg(not(debug_assertions))]
        {
            assert_eq!(
                app_settings_path,
                configuration_directory().join("app.json")
            );
            assert_eq!(
                legacy_settings_paths,
                [configuration_directory().join("settings.json")]
            );
        }
    }

    #[test]
    fn legacy_app_state_defaults_sidebar_presentation() {
        let state: AppState = serde_json::from_str(r#"{"app_state_version":1}"#).unwrap();

        assert_eq!(state.sidebar_grouping, SidebarGrouping::Updated);
        assert_eq!(state.sidebar_ordering, SidebarOrdering::Newest);
        assert_eq!(state.last_runtime_mode, RuntimeMode::FullAccess);
    }

    #[test]
    fn new_tasks_inherit_the_remembered_access_mode() {
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.last_runtime_mode = RuntimeMode::Ask;

        let session = state.new_session(state.projects[0].id, ProviderKind::OpenCode);

        assert_eq!(session.runtime_mode, RuntimeMode::Ask);
        assert_eq!(state.app_state().last_runtime_mode, RuntimeMode::Ask);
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
    let Ok(ResponsePayload::BlobData { bytes }) =
        daemon.client().request(Uuid::nil(), Uuid::nil(), command)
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
