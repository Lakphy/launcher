//! Provider backend and driver-event wire translation for `launcher-daemon`.

mod authority;
pub(crate) mod discovery;
mod reducer;
mod runtime_start;
mod subagents;
use crate::persistence::journal::Operation;
use authority::Authority;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};

use crate::command_env::ensure_shell_environment;
use crate::{
    Backend, Command, EventSink, QuotaNotifier, Request, ResponsePayload, WireDriverEvent,
    WorkspaceOperation, WorkspaceResult,
};
use anyhow::{Context as _, anyhow, bail};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use uuid::Uuid;

use crate::attachments::AttachmentStore;
use crate::driver::{self, DriverHandle, DriverStartOptions, SessionOptions};
#[cfg(test)]
use crate::model::ActivityKind;
use crate::model::{AgentSession, DriverEvent, ProviderKind, ProviderResumeCursor, SessionStatus};
use crate::persistence::{ComposerDraftStore, PersistedState, StateStore};
use crate::settings::DaemonSettingsStore;
use launcher_protocol::provider_session::{ProviderSessionFork, ProviderSessionForkRequest};

/// How many fully hydrated transcripts the daemon keeps resident.
///
/// Hydration is a cache: consumers reload a released session from the store on
/// demand. Without a cap, a daemon that lives for days adopts the transcript
/// of every session its clients have touched — SaveTaskState pushes, hydrate
/// requests, forks — and resident memory grows without bound.
const RESIDENT_TRANSCRIPT_WINDOW: usize = 24;

/// Releases resident transcripts beyond the recency window after a save.
/// `pinned` names sessions with live runtimes; dirty sessions are skipped
/// inside [`PersistedState::trim_idle_transcripts`] because they hold unsaved
/// work.
fn trim_resident_transcripts(state: &mut PersistedState, pinned: &HashSet<Uuid>) {
    state.trim_idle_transcripts(pinned, RESIDENT_TRANSCRIPT_WINDOW);
}

pub struct LauncherBackend {
    store_id: Uuid,
    computer_host: Option<Uuid>,
    computer_guard: parking_lot::RwLock<()>,
    tasks: Arc<Authority>,
    updating_providers: crate::provider_maintenance::Updates,
    discovery: discovery::Discovery,
    terminals: crate::terminal::Registry,
    #[cfg(all(test, unix))]
    terminal_shell: Option<crate::terminal::Shell>,
    settings: Arc<DaemonSettingsStore>,
    composer_drafts: ComposerDraftStore,
    attachments: AttachmentStore,
    quota_history: Arc<crate::quota_history::QuotaHistoryStore>,
    quota: Arc<crate::quota_coordinator::QuotaCoordinator>,
    usage_scan_cache: Mutex<crate::usage_history::ScanCache>,
    usage_snapshot_cache: Mutex<
        HashMap<
            (crate::usage_history::UsageWindow, Vec<PathBuf>),
            (std::time::Instant, crate::usage_history::UsageHistory),
        >,
    >,
    data_dir: std::path::PathBuf,
    default_cwd: std::path::PathBuf,
}

impl LauncherBackend {
    pub fn with_computer_host(mut self, credential: Option<Uuid>) -> Self {
        self.computer_host =
            credential.filter(|key| !key.is_nil() && crate::computer_use::host_available());
        self
    }

    pub fn new(settings: DaemonSettingsStore, task_store: StateStore) -> anyhow::Result<Self> {
        let mut task_state = task_store
            .load()
            .context("could not load Launcher task database")?;
        let store_id = task_store.store_id()?;
        let removed_session_ids = task_store.removed_session_ids()?;
        migrate_projectless_state(&task_store, &mut task_state)?;
        let composer_drafts = ComposerDraftStore::for_state_path(task_store.path());
        let attachments = AttachmentStore::new(
            task_store
                .path()
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .join("attachments"),
        );
        let data_dir = task_store
            .path()
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .to_owned();
        let settings = Arc::new(settings);
        let quota_history = Arc::new(crate::quota_history::QuotaHistoryStore::for_state_path(
            task_store.path(),
        ));
        let quota = Arc::new(crate::quota_coordinator::QuotaCoordinator::new(
            Arc::clone(&settings),
            Arc::clone(&quota_history),
        ));
        Ok(Self {
            store_id,
            computer_host: None,
            computer_guard: parking_lot::RwLock::new(()),
            tasks: Arc::new(Authority::new(
                task_store,
                task_state,
                removed_session_ids,
                Arc::clone(&settings),
            )?),
            updating_providers: Default::default(),
            discovery: discovery::Discovery::default(),
            terminals: crate::terminal::Registry::new()?,
            #[cfg(all(test, unix))]
            terminal_shell: None,
            settings,
            composer_drafts,
            attachments,
            quota_history,
            quota,
            usage_scan_cache: Mutex::new(HashMap::new()),
            usage_snapshot_cache: Mutex::new(HashMap::new()),
            data_dir,
            default_cwd: std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        })
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_terminal_shell(mut self, shell: crate::terminal::Shell) -> Self {
        self.terminal_shell = Some(shell);
        self
    }

    fn open_terminal(
        &self,
        cwd: &Path,
        cols: u16,
        rows: u16,
        events: crate::terminal::Output,
    ) -> anyhow::Result<crate::terminal::DaemonTerminal> {
        #[cfg(all(test, unix))]
        if let Some(shell) = &self.terminal_shell {
            return crate::terminal::DaemonTerminal::open_with_shell(
                cwd,
                cols,
                rows,
                events,
                shell.clone(),
            );
        }
        ensure_shell_environment();
        crate::terminal::DaemonTerminal::open(cwd, cols, rows, events)
    }
}

/// Storage-layout migrations belong to the daemon because both the database
/// rows and the directories name paths on its host. Persist after each move
/// so a later failure cannot leave an earlier project pointing at its old
/// location in SQLite.
fn host_project(path: PathBuf) -> anyhow::Result<crate::model::Project> {
    anyhow::ensure!(
        path.is_absolute(),
        "Choose an absolute directory on the daemon host"
    );
    let path = std::fs::canonicalize(path)?;
    std::fs::read_dir(&path).context("Cannot open project directory")?;
    let mut project = crate::model::Project::from_path(path);
    project.projectless = Some(crate::projectless::is_projectless_path(&project.path));
    if project.is_projectless() {
        project.name = crate::model::Project::PROJECTLESS_NAME.to_owned();
    }
    Ok(project)
}

fn migrate_projectless_state(
    task_store: &StateStore,
    task_state: &mut PersistedState,
) -> anyhow::Result<()> {
    let indices = task_state
        .projects
        .iter()
        .enumerate()
        .filter_map(|(index, project)| {
            crate::projectless::needs_migration(&project.path).then_some(index)
        })
        .collect::<Vec<_>>();
    for index in indices {
        let old_path = task_state.projects[index].path.clone();
        let workspace = crate::projectless::migrate_workspace(&old_path).with_context(|| {
            format!(
                "could not move projectless workspace {} under ~/.launcher/projects",
                old_path.display()
            )
        })?;
        task_state.projects[index].name = crate::model::Project::PROJECTLESS_NAME.to_owned();
        task_state.projects[index].path = workspace.cwd;
        task_store
            .save(task_state)
            .context("could not persist migrated projectless workspace")?;
    }
    Ok(())
}

impl LauncherBackend {
    fn execute_request(
        &self,
        request: Request,
        events: EventSink,
    ) -> anyhow::Result<ResponsePayload> {
        let session_id = request.session_id;
        let runtime_id = request.runtime_id;
        if self.tasks.computer_runtime(session_id)
            && matches!(
                request.command,
                Command::Prompt { .. }
                    | Command::Steer { .. }
                    | Command::Cancel
                    | Command::CancelTurn { .. }
                    | Command::Respond { .. }
                    | Command::RespondUserInput { .. }
                    | Command::ApplyOptions { .. }
                    | Command::Goal { .. }
                    | Command::RenameSession { .. }
                    | Command::Fork { .. }
                    | Command::ForkSessionFromResponse { .. }
                    | Command::StopBackgroundWork { .. }
                    | Command::CloseSession
                    | Command::RemoveSession
                    | Command::CommitSession { .. }
                    | Command::Start { .. }
                    | Command::StartTask { .. }
            )
        {
            events.require_computer(false)?;
        }
        match request.command {
            Command::AuthorizeComputerUse { credential } => {
                events.authorize_computer(credential)?;
                Ok(ResponsePayload::Ack)
            }
            Command::SetComputerUse { enabled } => {
                events.require_computer(true)?;
                if !enabled {
                    self.tasks.revoke_computer(&events)?;
                }
                self.settings.set_computer_use_enabled(enabled)?;
                Ok(ResponsePayload::Ack)
            }
            Command::RevokeComputerApp { bundle_id } => {
                events.require_computer(true)?;
                self.tasks.revoke_computer(&events)?;
                let mut apps = self.settings.get().computer_use_allowed_apps;
                apps.retain(|app| app.bundle_id != bundle_id);
                self.settings.set_computer_use_allowed_apps(apps)?;
                Ok(ResponsePayload::Ack)
            }
            Command::InviteComputerUse => {
                anyhow::ensure!(
                    self.settings.get().computer_use_enabled,
                    "Computer Use is disabled"
                );
                Ok(ResponsePayload::ComputerUseInvite {
                    credential: events.invite_computer()?,
                })
            }
            Command::WatchComputerUse { watching } => {
                anyhow::ensure!(
                    !watching || self.tasks.computer_runtime(session_id),
                    "Computer Use is not active"
                );
                events.watch_computer(watching)?;
                Ok(ResponsePayload::Ack)
            }
            Command::StopComputerUse { turn_id } => {
                events.require_computer(false)?;
                self.tasks
                    .stop_computer(session_id, runtime_id, Some(turn_id), &events)?;
                Ok(ResponsePayload::Ack)
            }
            Command::CancelComputerUse
            | Command::RunComputerTool { .. }
            | Command::RejectComputerTool { .. } => {
                bail!("legacy Computer Use controls are disabled")
            }
            Command::AttachSession => {
                let runtime = self.tasks.sessions.lock().get(&session_id).cloned();
                let Some((runtime_id, driver)) = runtime else {
                    return Ok(ResponsePayload::SessionRuntime {
                        runtime_id: None,
                        supports_steer: false,
                        pending_challenges: None,
                        subagents: None,
                    });
                };
                self.tasks.observe_runtime(session_id, &events);
                Ok(ResponsePayload::SessionRuntime {
                    runtime_id: Some(runtime_id),
                    supports_steer: driver.supports_steer(),
                    pending_challenges: Some(self.tasks.pending_challenges(session_id)),
                    subagents: self
                        .tasks
                        .subagent_snapshot(session_id, runtime_id, &events)?,
                })
            }
            Command::GetSettings => {
                let settings = self.settings.get();
                events.remember_settings(&settings);
                Ok(ResponsePayload::Settings { settings })
            }
            Command::PatchSettings { base, settings } => {
                let settings = self.settings.patch(&base, &settings)?;
                events.remember_settings(&settings);
                Ok(ResponsePayload::Settings { settings })
            }
            Command::UpdateSettings { settings } => {
                let base = events
                    .observed_settings()
                    .context("Reload settings before editing")?;
                let saved = self.settings.patch(&base, &settings)?;
                events.remember_settings(&saved);
                Ok(ResponsePayload::Ack)
            }
            // Compatibility acknowledgement for older clients. The UI locale belongs to the device.
            Command::SetLocale { .. } => Ok(ResponsePayload::Ack),
            Command::ProbeProvider {
                provider,
                binary_override: _,
                discover_models,
                probe_version,
            } => {
                let settings = self.settings.get();
                let binary_override = settings.provider_binary_overrides.get(&provider).cloned();
                ensure_shell_environment();
                let mut probe = match binary_override.as_deref() {
                    override_value if discover_models || probe_version => {
                        crate::model::provider_probe(provider, override_value)
                    }
                    override_value => crate::model::cached_provider_probe(provider, override_value),
                };
                let version = probe_version
                    .then(|| {
                        probe
                            .path
                            .as_deref()
                            .and_then(crate::model::probe_provider_version)
                    })
                    .flatten();
                if discover_models {
                    probe = crate::model::discover_provider_models(probe);
                }
                self.quota
                    .remember_cli_version(provider, version.as_deref());
                Ok(ResponsePayload::ProviderProbe { probe, version })
            }
            Command::CancelProviderUpdate {
                provider,
                update_request_id,
            } => {
                anyhow::ensure!(
                    cfg!(unix),
                    "Installer cancellation requires process group support"
                );
                self.updating_providers.cancel(provider, update_request_id);
                Ok(ResponsePayload::Ack)
            }
            Command::UpdateProviderClient {
                provider,
                expected_path,
                report_progress,
            } => {
                let update = self
                    .updating_providers
                    .begin(provider, request.request_id)?;
                ensure_shell_environment();
                let settings = self.settings.get();
                let binary_override = settings
                    .provider_binary_overrides
                    .get(&provider)
                    .map(String::as_str);
                let probe = crate::model::provider_probe(provider, binary_override);
                if probe.path.as_ref() != Some(&expected_path) {
                    bail!(
                        "The configured {} executable has changed. Refresh provider detection and try again.",
                        provider.display_name()
                    );
                }
                let progress = report_progress == Some(true) && !request.request_id.is_nil();
                let result = update.run(
                    probe,
                    crate::provider_maintenance::UPDATE_TIMEOUT,
                    |stage| {
                        // Only offer cancellation when the installer and its helpers
                        // share a process group that we can terminate together.
                        if progress
                            && (cfg!(unix)
                                || stage == launcher_protocol::ProviderUpdateStage::Verifying)
                        {
                            events.update_progress(request.request_id, stage);
                        }
                    },
                )?;
                if let ResponsePayload::ProviderProbe { version, .. }
                | ResponsePayload::ProviderUpdateFailed { version, .. } = &result
                {
                    self.quota
                        .remember_cli_version(provider, version.as_deref());
                }
                if !progress && let ResponsePayload::ProviderUpdateFailed { failure, .. } = &result
                {
                    use launcher_protocol::ProviderUpdateFailure::*;
                    match failure {
                        TimedOut => bail!("Client update timed out"),
                        Cancelled => bail!("Client update cancelled"),
                        Failed { message } => bail!("{message}"),
                    }
                }
                Ok(result)
            }
            Command::RefreshProviderModels {
                provider,
                binary_override: _,
            } => {
                let settings = self.settings.get();
                let binary_override = settings.provider_binary_overrides.get(&provider).cloned();
                ensure_shell_environment();
                let mut probe = crate::model::provider_probe(provider, binary_override.as_deref());
                let binary = probe
                    .path
                    .as_deref()
                    .context("Agent client is no longer installed")?;
                crate::provider_maintenance::refresh_catalog_source(provider, binary)?;
                let (models, presets, instance) =
                    crate::model_catalog::discover_live_catalog(provider, binary);
                probe.instance_id = Some(instance.id);
                probe.models = models.context("The client returned no live model list")?;
                probe.catalog_source = Some(crate::model::CatalogSource::Live);
                probe.agent_presets = presets;
                Ok(ResponsePayload::ProviderProbe {
                    probe,
                    version: None,
                })
            }
            Command::InspectProvider {
                provider,
                project_root,
                binary_override: _,
            } => {
                let settings = self.settings.get();
                let binary_override = settings.provider_binary_overrides.get(&provider).cloned();
                ensure_shell_environment();
                let snapshot = crate::provider_inspect::inspect_provider(
                    provider,
                    project_root.as_deref(),
                    binary_override.as_deref(),
                );
                Ok(ResponsePayload::ProviderInspection { snapshot })
            }
            Command::ReadProviderSkill {
                provider,
                project_root,
                path,
            } => {
                ensure_shell_environment();
                let document = crate::provider_config_edit::read_provider_skill(
                    provider,
                    project_root.as_deref(),
                    &path,
                )?;
                Ok(ResponsePayload::ProviderSkillDocument { document })
            }
            Command::UpsertProviderSkill {
                provider,
                project_root,
                scope,
                original_path,
                name,
                description,
                body,
            } => {
                ensure_shell_environment();
                crate::provider_config_edit::upsert_provider_skill(
                    provider,
                    project_root.as_deref(),
                    &scope,
                    original_path.as_deref(),
                    &name,
                    &description,
                    &body,
                )?;
                Ok(ResponsePayload::Ack)
            }
            Command::DeleteProviderSkill {
                provider,
                project_root,
                path,
            } => {
                ensure_shell_environment();
                crate::provider_config_edit::delete_provider_skill(
                    provider,
                    project_root.as_deref(),
                    &path,
                )?;
                Ok(ResponsePayload::Ack)
            }
            Command::ReadProviderMcp {
                provider,
                project_root,
                name,
                scope,
                config_path,
            } => {
                ensure_shell_environment();
                let config = crate::provider_config_edit::read_provider_mcp(
                    provider,
                    project_root.as_deref(),
                    &name,
                    &scope,
                    config_path.as_deref(),
                )?;
                Ok(ResponsePayload::ProviderMcpConfig { config })
            }
            Command::UpsertProviderMcp {
                provider,
                project_root,
                original_name,
                config,
            } => {
                ensure_shell_environment();
                crate::provider_config_edit::upsert_provider_mcp(
                    provider,
                    project_root.as_deref(),
                    original_name.as_deref(),
                    &config,
                )?;
                Ok(ResponsePayload::Ack)
            }
            Command::DeleteProviderMcp {
                provider,
                project_root,
                name,
                scope,
                config_path,
            } => {
                ensure_shell_environment();
                crate::provider_config_edit::delete_provider_mcp(
                    provider,
                    project_root.as_deref(),
                    &name,
                    &scope,
                    config_path.as_deref(),
                )?;
                Ok(ResponsePayload::Ack)
            }
            Command::SetProviderMcpEnabled {
                provider,
                project_root,
                name,
                scope,
                config_path,
                enabled,
            } => {
                ensure_shell_environment();
                crate::provider_config_edit::set_provider_mcp_enabled(
                    provider,
                    project_root.as_deref(),
                    &name,
                    &scope,
                    config_path.as_deref(),
                    enabled,
                )?;
                Ok(ResponsePayload::Ack)
            }
            Command::LoadQuotaHistory { provider } => {
                ensure_shell_environment();
                let settings = self.settings.get();
                let (samples, providers_with_data) =
                    self.quota_history
                        .load(provider, &settings.disabled_providers, |kind| {
                            crate::provider_instance::quota_key(
                                kind,
                                settings
                                    .provider_binary_overrides
                                    .get(&kind)
                                    .map(String::as_str),
                            )
                        })?;
                Ok(ResponsePayload::QuotaHistory {
                    samples,
                    providers_with_data: Some(providers_with_data),
                })
            }
            Command::FetchPlanUsage {
                provider,
                binary_override: _,
                cli_version,
                force,
            } => {
                ensure_shell_environment();
                let usage = self.quota.fetch(
                    provider,
                    Some(request.request_id),
                    cli_version.as_deref(),
                    force,
                )?;
                Ok(ResponsePayload::PlanUsage { usage })
            }
            Command::ProbeComputerPermissions { prompt } => {
                events.require_computer(prompt)?;
                let mut permissions = if cfg!(target_os = "macos") || prompt {
                    crate::computer_use::probe_permissions(prompt)?
                } else {
                    // Other hosts check access through Cua Driver. Do not
                    // interpret their capabilities as macOS TCC permissions.
                    Default::default()
                };
                permissions.host_os = Some(std::env::consts::OS.to_owned());
                permissions.helper_name =
                    cfg!(target_os = "macos").then(crate::computer_use::helper_display_name);
                permissions.can_manage = Some(events.require_computer(true).is_ok());
                Ok(ResponsePayload::ComputerPermissions { permissions })
            }
            Command::LoadUsageHistory {
                window,
                project_roots,
            } => {
                const USAGE_SNAPSHOT_TTL: std::time::Duration = std::time::Duration::from_secs(5);
                let mut merged_roots: Vec<PathBuf> = {
                    let state = self.tasks.task_state.lock();
                    state
                        .projects
                        .iter()
                        .filter(|p| !p.is_projectless())
                        .map(|p| p.path.clone())
                        .collect()
                };
                merged_roots.extend(project_roots);
                merged_roots.sort();
                merged_roots.dedup();
                let cache_key = (window, merged_roots.clone());
                if let Some((cached_at, cached_history)) =
                    self.usage_snapshot_cache.lock().get(&cache_key)
                    && cached_at.elapsed() < USAGE_SNAPSHOT_TTL
                {
                    return Ok(ResponsePayload::UsageHistory {
                        history: cached_history.clone(),
                    });
                }
                let rates = crate::usage_history::load_rate_table(&self.data_dir);
                let history = crate::usage_history::scan(
                    &mut self.usage_scan_cache.lock(),
                    &rates,
                    window,
                    &merged_roots,
                );
                {
                    let mut snapshots = self.usage_snapshot_cache.lock();
                    if snapshots.len() >= 16 {
                        snapshots.retain(|_, (at, _)| at.elapsed() < USAGE_SNAPSHOT_TTL);
                    }
                    snapshots.insert(cache_key, (std::time::Instant::now(), history.clone()));
                }
                Ok(ResponsePayload::UsageHistory { history })
            }
            Command::LoadTaskState => {
                let state = self.tasks.task_state.lock();
                Ok(ResponsePayload::TaskState {
                    projects: state.projects.clone(),
                    sessions: state
                        .sessions
                        .iter()
                        .map(AgentSession::list_projection)
                        .collect(),
                    default_cwd: self.default_cwd.clone(),
                    projectless_root: crate::projectless::workspace_root(),
                    home_directory: dirs::home_dir(),
                })
            }
            Command::SessionHead => Ok(self.tasks.task_store.session_head(session_id)?.response()),
            Command::ReviewOperations => Ok(ResponsePayload::ReviewOperations {
                operations: self.tasks.task_store.review_operations(session_id)?,
            }),
            ref command @ Command::ResolveOperation {
                operation_id,
                expected_revision,
            } => {
                let op = Operation::new(request.request_id, session_id, command)?;
                if let Some(result) = self.tasks.task_store.replay_operation(&op)? {
                    return Ok(result);
                }
                self.tasks
                    .task_store
                    .resolve_operation(&op, operation_id, expected_revision)?;
                Ok(ResponsePayload::Ack)
            }
            command @ Command::CommitSession { .. } => {
                self.tasks
                    .commit_snapshot(request.request_id, session_id, command, &events)
            }
            Command::SaveTaskState {
                compact_ack,
                projects,
                live_session_ids: _,
                sessions,
            } => {
                if sessions
                    .iter()
                    .any(|session| self.tasks.computer_runtime(session.id))
                {
                    events.require_computer(false)?;
                }
                let active_runtimes = self
                    .tasks
                    .sessions
                    .lock()
                    .iter()
                    .map(|(session_id, (runtime_id, _))| (*session_id, *runtime_id))
                    .collect::<HashMap<_, _>>();
                // v9 can register a project with its first task. Only the id is
                // supplied by that client. Never stat old snapshot entries, which
                // can point at moved, unmounted or migrated directories.
                let mut additions = Vec::new();
                if !projects.is_empty() {
                    let known: HashSet<_> = self
                        .tasks
                        .task_state
                        .lock()
                        .projects
                        .iter()
                        .map(|p| p.id)
                        .collect();
                    for candidate in projects {
                        if !known.contains(&candidate.id) {
                            anyhow::ensure!(!candidate.id.is_nil(), "Missing project identity");
                            let mut project = host_project(candidate.path)?;
                            project.id = candidate.id;
                            additions.push(project);
                        }
                    }
                }
                let mut state = self.tasks.task_state.lock();
                let mut merged_projects = state.projects.clone();
                for project in additions {
                    if let Some(existing) = merged_projects.iter().find(|p| p.id == project.id) {
                        anyhow::ensure!(
                            existing.path == project.path,
                            "Project identity changed. Refresh projects."
                        );
                        continue;
                    }
                    anyhow::ensure!(
                        !merged_projects.iter().any(|p| p.path == project.path),
                        "Project already registered on this daemon. Refresh projects."
                    );
                    merged_projects.push(project);
                }
                let removed_session_ids = self.tasks.removed_session_ids.lock();
                let mut late_queues = Vec::new();
                let mut updates = Vec::with_capacity(sessions.len());
                let mut saved_ids = Vec::with_capacity(sessions.len());
                let mut seen = HashSet::with_capacity(sessions.len());
                let mut submitted_queues = HashMap::<Uuid, HashSet<Uuid>>::new();
                let mut queue_versions = HashMap::new();
                for mut incoming in sessions {
                    if removed_session_ids.contains(&incoming.id) {
                        continue;
                    }
                    if !seen.insert(incoming.id) {
                        bail!("conflicting task updates")
                    }
                    // Hydration can retire a pre-upgrade steer. Check this
                    // writer's snapshot against the resulting queue and head.
                    let mut existing = state.sessions.iter_mut().find(|s| s.id == incoming.id);
                    if incoming.detail_loaded
                        && let Some(current) = existing.as_deref_mut()
                    {
                        self.tasks.task_store.hydrate(current)?;
                    }
                    // A save can rename or edit a task but cannot retarget it.
                    // Materialized paths come from the daemon's creation receipt.
                    use crate::model::SessionWorkspace;
                    if let Some(current) = existing.as_deref() {
                        anyhow::ensure!(
                            incoming.project_id == current.project_id,
                            "Task project changed. Reload this task."
                        );
                        if current.has_started() || current.workspace.path().is_some() {
                            incoming.workspace = current.workspace.clone();
                        }
                    } else if incoming.detail_loaded {
                        anyhow::ensure!(
                            merged_projects.iter().any(|p| p.id == incoming.project_id),
                            "Register the project on this daemon first."
                        );
                    }
                    if incoming.workspace.path().is_some()
                        && existing
                            .as_deref()
                            .is_none_or(|s| s.workspace.path().is_none())
                    {
                        let Some(ResponsePayload::Workspace {
                            result: WorkspaceResult::WorktreeCreated { worktree },
                        }) = self
                            .tasks
                            .task_store
                            .replay_operation(&Operation::task_workspace(
                                incoming.id,
                                incoming.project_id,
                            ))?
                        else {
                            bail!("Create the task worktree on this daemon first.")
                        };
                        incoming.workspace = SessionWorkspace::Worktree {
                            path: worktree.path,
                            branch: worktree.branch,
                        };
                    }
                    let retired = self
                        .tasks
                        .task_store
                        .reconcile_incoming_queue(&mut incoming, existing.as_deref())?;
                    if compact_ack == Some(true) && incoming.detail_loaded {
                        submitted_queues.insert(
                            incoming.id,
                            incoming.queued_messages.iter().map(|m| m.id).collect(),
                        );
                    }
                    if let Some(existing) = existing {
                        let head = self.tasks.task_store.session_head(incoming.id)?;
                        if !incoming.detail_loaded {
                            if head.explicit_edit && incoming.updated_at <= existing.updated_at {
                                saved_ids.push(existing.id);
                                continue;
                            }
                            let mut merged = existing.clone();
                            merge_skeleton_metadata(&mut merged, incoming);
                            incoming = merged;
                        } else {
                            let mut confirmed_edit = false;
                            if !existing.queued_messages.is_empty()
                                || !incoming.queued_messages.is_empty()
                            {
                                let (observed, version) = events.observed_queue(existing.id);
                                // Compare with the writer's last successful queue save, not
                                // the most recent assistant delta. Only observed IDs can be
                                // cancelled, even if another connection appended new work.
                                if head.daemon
                                    && let Some(mut edit) = QueueVersion::for_save(
                                        existing,
                                        &incoming,
                                        active_runtimes.get(&existing.id).copied(),
                                    )
                                {
                                    if let Some(old) = version.filter(|v| edit.same_turn(*v)) {
                                        confirmed_edit = !retired && edit.covers(old);
                                        if !confirmed_edit {
                                            // A replay cannot lower this connection's watermark
                                            // or make it forget the IDs it already observed.
                                            edit = old;
                                            if let Some(ids) =
                                                submitted_queues.get_mut(&existing.id)
                                            {
                                                ids.extend(&observed);
                                            }
                                        }
                                    }
                                    queue_versions.insert(existing.id, edit);
                                }
                                protect_unobserved_queue(
                                    existing,
                                    &mut incoming,
                                    &observed,
                                    head.daemon,
                                );
                            }
                            if head.daemon {
                                // A task save can arrive after the worker finished
                                // with an empty queue. Wake only the same runtime.
                                let late = existing.queued_messages.is_empty()
                                    && queued_during_latest_turn(existing, &incoming)
                                    && existing.turns.last().is_some_and(|t| {
                                        t.status == crate::model::TurnStatus::Completed
                                    })
                                    && existing.runtime_event_cursor.is_some_and(|c| {
                                        active_runtimes.get(&existing.id) == Some(&c.runtime_id)
                                    });
                                // A v9 echo can contain completely different
                                // assistant UUIDs. Only a real metadata change
                                // is a write; echoes must not advance revision.
                                match merge_legacy_projection(
                                    existing,
                                    incoming,
                                    retired,
                                    &head,
                                    confirmed_edit,
                                ) {
                                    Some(changed) => incoming = changed,
                                    None => {
                                        saved_ids.push(existing.id);
                                        continue;
                                    }
                                }
                                if late
                                    && !incoming.queued_messages.is_empty()
                                    && let Some(last) = existing.turns.last()
                                {
                                    late_queues.push((incoming.id, last.id));
                                }
                            } else if retired
                                || session_projection_precedes(
                                    existing,
                                    &incoming,
                                    active_runtimes.get(&incoming.id).copied(),
                                )
                            {
                                let mut merged = existing.clone();
                                merge_stale_session_metadata(&mut merged, incoming);
                                incoming = merged;
                            }
                        }
                    } else if !incoming.detail_loaded {
                        continue;
                    }
                    saved_ids.push(incoming.id);
                    updates.push(incoming);
                }
                drop(removed_session_ids);
                self.tasks.task_store.update_sessions(
                    &mut state,
                    merged_projects,
                    updates,
                    None,
                )?;
                for (id, turn_id) in late_queues {
                    self.tasks.wake_queue(id, turn_id);
                }
                let sessions = saved_ids
                    .into_iter()
                    .filter_map(|session_id| {
                        state
                            .sessions
                            .iter()
                            .find(|session| session.id == session_id)
                            .map(|session| {
                                // Publish observations only after SQLite succeeded.
                                // A compact ACK never reveals another writer's
                                // pending queue to this connection.
                                if compact_ack != Some(true) {
                                    if session.detail_loaded {
                                        events.remember_queue(
                                            session.id,
                                            queue_ids(session),
                                            queue_versions.remove(&session.id),
                                        );
                                    }
                                    return session.clone();
                                }
                                if let Some(submitted) = submitted_queues.get(&session.id) {
                                    events.remember_queue(
                                        session.id,
                                        acknowledged_queue(session, submitted),
                                        queue_versions.remove(&session.id),
                                    );
                                }
                                // The server builds its SessionCatalogEntry before
                                // reducing the response to Ack. Keep its metadata,
                                // but avoid copying the full saved transcript.
                                let mut summary = session.list_projection();
                                summary.workspace = session.workspace.clone();
                                summary.runtime_mode = session.runtime_mode;
                                summary.reasoning_effort = session.reasoning_effort.clone();
                                summary.service_tier = session.service_tier.clone();
                                summary.context_window = session.context_window.clone();
                                summary.agent_preset = session.agent_preset.clone();
                                summary.provider_cursor = session.provider_cursor.clone();
                                summary.thread_goal = session.thread_goal.clone();
                                summary.queued_messages = session.queued_messages.clone();
                                summary
                            })
                    })
                    .collect();
                // The save above can adopt full transcripts for every session
                // the client touched. Keep only the recent window resident;
                // the echoed clones above still carry the saved detail.
                trim_resident_transcripts(&mut state, &active_runtimes.keys().copied().collect());
                Ok(ResponsePayload::TaskStateSaved { sessions })
            }
            Command::RemoveSession => {
                {
                    let mut state = self.tasks.task_state.lock();
                    let projects = state.projects.clone();
                    self.tasks.task_store.update_sessions(
                        &mut state,
                        projects,
                        Vec::new(),
                        Some(session_id),
                    )?;
                    self.tasks.removed_session_ids.lock().insert(session_id);
                }
                let removed = self.tasks.sessions.lock().remove(&session_id);
                self.tasks.forget(session_id);
                self.tasks.set_unread(session_id, None, &events);
                events.remember_queue(session_id, Vec::new(), None);
                drop(removed);
                let _ = self.composer_drafts.remove_session(session_id);
                Ok(ResponsePayload::Ack)
            }
            Command::HydrateSession { session_id } => {
                // Live runtimes stay resident; everything else is trimmed to
                // the recency window once the response is built.
                let pinned = self.tasks.sessions.lock().keys().copied().collect();
                let mut state = self.tasks.task_state.lock();
                let session = if let Some(session) = state
                    .sessions
                    .iter_mut()
                    .find(|session| session.id == session_id)
                {
                    self.tasks.task_store.hydrate(session)?;
                    Some(session.clone())
                } else {
                    None
                };
                trim_resident_transcripts(&mut state, &pinned);
                events.remember_queue(
                    session_id,
                    session.as_ref().map(queue_ids).unwrap_or_default(),
                    session.as_ref().and_then(QueueVersion::hydrated),
                );
                Ok(ResponsePayload::Session { session })
            }
            Command::ListSubagents { session_id, before } => {
                let active = self.tasks.child_generation(session_id);
                Ok(self
                    .tasks
                    .task_store
                    .list_subagents(session_id, before, active)?)
            }
            Command::ReadToolOutput {
                session_id,
                output_id,
            } => Ok(ResponsePayload::ToolOutput {
                output: self
                    .tasks
                    .task_store
                    .read_tool_output(session_id, output_id)?,
            }),
            Command::ReadSubagentOutput {
                session_id,
                id,
                offset,
            } => Ok(self
                .tasks
                .task_store
                .read_subagent_output(session_id, id, offset)?),
            Command::SearchSessionMessages { query, limit } => {
                anyhow::ensure!(query.len() <= 4096, "search query is too long");
                let matches = self
                    .tasks
                    .task_store
                    .session_message_search(query, limit.min(200))()?;
                Ok(ResponsePayload::SessionMessageMatches { matches })
            }
            Command::ListProviderSessions { provider, limit } => {
                const MAX_PROVIDER_SESSIONS: usize = 500;
                let limit = limit.min(MAX_PROVIDER_SESSIONS);
                if limit == 0 {
                    return Ok(ResponsePayload::ProviderSessions {
                        sessions: Vec::new(),
                    });
                }
                ensure_shell_environment();
                let settings = self.settings.get();
                if settings.disabled_providers.contains(&provider) {
                    return Ok(ResponsePayload::ProviderSessions {
                        sessions: Vec::new(),
                    });
                }
                let binary_override = settings
                    .provider_binary_overrides
                    .get(&provider)
                    .map(String::as_str);
                let Some(binary) = crate::model::provider_probe(provider, binary_override).path
                else {
                    return Ok(ResponsePayload::ProviderSessions {
                        sessions: Vec::new(),
                    });
                };
                // Discovery is deliberately provider-scoped. Opening Resume
                // must not start every installed agent CLI, and another
                // provider is queried only after the user explicitly picks it.
                let mut sessions = match provider {
                    ProviderKind::Amp => {
                        crate::amp_session::list_provider_sessions(&binary, limit)?
                    }
                    ProviderKind::Claude => crate::claude_session::list_provider_sessions(limit)?,
                    ProviderKind::Codex => {
                        crate::codex_session::list_provider_sessions(&binary, limit)?
                    }
                    ProviderKind::Antigravity | ProviderKind::Cursor | ProviderKind::Fx => {
                        crate::acp_session::list_provider_sessions(provider, &binary, &[], limit)?
                    }
                    ProviderKind::OpenCode => {
                        crate::opencode_session::list_provider_sessions(&binary, limit)?
                    }
                    ProviderKind::DeepSeek => {
                        crate::deepseek_session::list_provider_sessions(&binary, limit)?
                    }
                    ProviderKind::Grok => crate::grok_session::list_provider_sessions(limit)?,
                    ProviderKind::Kimi => crate::kimi_session::list_provider_sessions(limit)?,
                    ProviderKind::OhMyPi | ProviderKind::Pi => {
                        crate::pi_session::list_provider_sessions(provider, limit)?
                    }
                };
                sessions.sort_by(|a, b| {
                    b.updated_at
                        .cmp(&a.updated_at)
                        .then_with(|| a.title.cmp(&b.title))
                });
                let imported = {
                    let state = self.tasks.task_state.lock();
                    state
                        .sessions
                        .iter()
                        .filter_map(|session| session.provider_cursor.as_ref())
                        .map(|cursor| (cursor.provider(), cursor.native_id().to_owned()))
                        .collect::<HashSet<_>>()
                };
                sessions.retain(|session| {
                    !imported.contains(&(session.provider(), session.cursor.native_id().to_owned()))
                });
                sessions.truncate(limit);
                Ok(ResponsePayload::ProviderSessions { sessions })
            }
            Command::LoadProviderSession { cursor, cwd } => {
                // Preserve every native turn shell for exact provider turn
                // numbering, but bound imported display text to recent turns.
                const VISIBLE_TURN_LIMIT: usize = 100;
                let history = match &cursor {
                    ProviderResumeCursor::Amp { thread_id, .. } => {
                        let binary = self.provider_binary(ProviderKind::Amp)?;
                        crate::amp_session::provider_session_history(
                            &binary,
                            &cwd,
                            thread_id,
                            VISIBLE_TURN_LIMIT,
                        )?
                    }
                    ProviderResumeCursor::Claude { session_id, .. } => {
                        self.provider_binary(ProviderKind::Claude)?;
                        crate::claude_session::provider_session_history(
                            session_id,
                            VISIBLE_TURN_LIMIT,
                        )?
                    }
                    ProviderResumeCursor::Codex { thread_id } => {
                        let binary = self.provider_binary(ProviderKind::Codex)?;
                        crate::codex_session::provider_session_history(
                            &binary,
                            thread_id,
                            VISIBLE_TURN_LIMIT,
                        )?
                    }
                    // OpenCode is not an ACP provider: its history comes from
                    // the adopted background service's own export route.
                    ProviderResumeCursor::OpenCode { session_id, .. } => {
                        let binary = self.provider_binary(ProviderKind::OpenCode)?;
                        crate::opencode_session::provider_session_history(
                            &binary,
                            session_id,
                            VISIBLE_TURN_LIMIT,
                        )?
                    }
                    ProviderResumeCursor::Antigravity { session_id, .. }
                    | ProviderResumeCursor::Cursor { session_id, .. }
                    | ProviderResumeCursor::Fx { session_id }
                    | ProviderResumeCursor::Grok { session_id }
                    | ProviderResumeCursor::Kimi { session_id } => {
                        let provider = cursor.provider();
                        let binary = self.provider_binary(provider)?;
                        crate::acp_session::provider_session_history(
                            provider,
                            &binary,
                            &cwd,
                            session_id,
                            VISIBLE_TURN_LIMIT,
                        )?
                    }
                    ProviderResumeCursor::DeepSeek { session_id } => {
                        let binary = self.provider_binary(ProviderKind::DeepSeek)?;
                        crate::deepseek_session::provider_session_history(
                            &binary,
                            session_id,
                            VISIBLE_TURN_LIMIT,
                        )?
                    }
                    ProviderResumeCursor::OhMyPi {
                        session_id,
                        session_file,
                    }
                    | ProviderResumeCursor::Pi {
                        session_id,
                        session_file,
                    } => {
                        self.provider_binary(cursor.provider())?;
                        let session_file = session_file.as_deref().ok_or_else(|| {
                            anyhow!(
                                "{} did not report its native session file",
                                cursor.provider().display_name()
                            )
                        })?;
                        crate::pi_session::provider_session_history(
                            cursor.provider(),
                            session_id,
                            session_file,
                            VISIBLE_TURN_LIMIT,
                        )?
                    }
                };
                Ok(ResponsePayload::ProviderSessionHistory { history })
            }
            Command::LoadComposerDrafts => Ok(ResponsePayload::ComposerDrafts {
                drafts: self.composer_drafts.load()?,
            }),
            Command::SaveComposerDrafts { drafts, generation } => {
                self.composer_drafts.save(drafts, generation)?;
                Ok(ResponsePayload::Ack)
            }
            Command::ApplyComposerDraftChanges { changes } => {
                self.composer_drafts.apply_changes(changes)?;
                Ok(ResponsePayload::Ack)
            }
            Command::CompareComposerDraftChanges { changes } => {
                let targets = self.composer_drafts.compare_changes(changes)?;
                Ok(if targets.is_empty() {
                    ResponsePayload::Ack
                } else {
                    ResponsePayload::DraftConflicts { targets }
                })
            }
            Command::StoreBlob { mime_type, bytes } => {
                let reference = self
                    .tasks
                    .task_store
                    .blobs()
                    .store_image_bytes(&mime_type, &bytes)?;
                let path = self
                    .tasks
                    .task_store
                    .blobs()
                    .path_for(&reference)
                    .ok_or_else(|| anyhow!("stored blob has no daemon path"))?;
                Ok(ResponsePayload::BlobStored { reference, path })
            }
            Command::Transfer { operation } => Ok(ResponsePayload::Transfer {
                result: events.transfers()?.apply(&self.attachments, operation)?,
            }),
            Command::ImportAttachment { name, upload } => Ok(ResponsePayload::AttachmentStored {
                attachment: self.attachments.import(&name, upload)?,
            }),
            Command::ImportPathAttachment { path } => Ok(ResponsePayload::AttachmentStored {
                attachment: self.attachments.import_path(&path)?,
            }),
            Command::ReadBlob { reference } => {
                let path = self
                    .tasks
                    .task_store
                    .blobs()
                    .path_for(&reference)
                    .ok_or_else(|| anyhow!("invalid blob reference"))?;
                Ok(ResponsePayload::BlobData {
                    bytes: std::fs::read(path)?,
                })
            }
            Command::ReadAttachment { reference, path } => Ok(ResponsePayload::BlobData {
                bytes: self.attachments.read_file(&reference, &path)?,
            }),
            // Legacy clients used to trigger a whole-database scan after
            // every removal. The daemon now batches reclamation itself.
            Command::SweepBlobs => Ok(ResponsePayload::Ack),
            ref cmd @ Command::ForkSessionFromResponse {
                turn_count,
                expected_tail_id,
            } => {
                let op = Operation::new(request.request_id, session_id, cmd)?;
                if let Some(prior) = self.tasks.task_store.replay_operation(&op)? {
                    return Ok(prior);
                }
                // A successful fork and its replay receipt commit together.
                // An ambiguous failure must not replay the provider request.
                let result = self
                    .fork_session_from_response(session_id, turn_count, expected_tail_id, &op)
                    .map(|session| ResponsePayload::SessionForked { session });
                if result.is_err() {
                    self.tasks.task_store.finish_external(&op, None)?;
                }
                result
            }
            Command::ForkProviderSession { request } => {
                Ok(ResponsePayload::ProviderSessionForked {
                    result: fork_provider_session(request)?,
                })
            }
            Command::Workspace {
                operation: WorkspaceOperation::EnsureProject { path },
            } => {
                let project = host_project(path)?;
                // Probe aliases from old clients outside the catalog lock. New
                // registrations always compare canonical paths under that lock.
                let snapshot = self.tasks.task_state.lock().projects.clone();
                let alias = snapshot
                    .iter()
                    .find(|p| p.path == project.path)
                    .or_else(|| {
                        snapshot.iter().find(|p| {
                            std::fs::canonicalize(&p.path).is_ok_and(|path| path == project.path)
                        })
                    })
                    .map(|p| p.id);
                let mut state = self.tasks.task_state.lock();
                let project = if let Some(existing) = state
                    .projects
                    .iter()
                    .find(|p| p.path == project.path || Some(p.id) == alias)
                {
                    existing.clone()
                } else {
                    state.projects.push(project.clone());
                    if let Err(error) = self.tasks.task_store.save(&mut state) {
                        state.projects.pop();
                        return Err(error.into());
                    }
                    project
                };
                Ok(ResponsePayload::Workspace {
                    result: WorkspaceResult::Project { project },
                })
            }
            Command::Workspace {
                operation:
                    WorkspaceOperation::CreateWorktree {
                        project_id,
                        session_id,
                        prompt,
                        base_branch,
                        ..
                    },
            } => self.create_task_workspace(project_id, session_id, prompt, base_branch),
            Command::Workspace {
                operation:
                    operation @ (WorkspaceOperation::ReadEditorDraft { .. }
                    | WorkspaceOperation::PutEditorDraft { .. }),
            } => Ok(ResponsePayload::Workspace {
                result: crate::workspace::editor_draft::execute(&self.data_dir, operation)?,
            }),
            Command::Workspace { mut operation } => {
                match &mut operation {
                    WorkspaceOperation::DiscoverSlashCommands {
                        provider,
                        binary_override,
                        ..
                    } => {
                        *binary_override = self
                            .settings
                            .get()
                            .provider_binary_overrides
                            .get(provider)
                            .cloned()
                    }
                    WorkspaceOperation::GenerateCommitMessage { invocation, .. } => {
                        invocation.binary = self.provider_binary(invocation.provider)?
                    }
                    _ => {}
                }
                Ok(ResponsePayload::Workspace {
                    result: crate::workspace::execute_for_client(operation, Some(&events))?,
                })
            }
            command @ (Command::OpenTerminal { .. }
            | Command::CreateTerminal { .. }
            | Command::ListTerminals { .. }
            | Command::AttachTerminal { .. }
            | Command::DetachTerminal
            | Command::SetTerminalKeepAlive { .. }
            | Command::WriteTerminal { .. }
            | Command::ResizeTerminal { .. }
            | Command::CloseTerminal) => self.terminals.handle(
                session_id,
                runtime_id,
                request.request_id.is_nil(),
                command,
                events,
                |cwd, cols, rows, output| self.open_terminal(cwd, cols, rows, output),
            ),
            Command::ReadRuntimeOptions => self.tasks.runtime_options(session_id, runtime_id),
            command @ (Command::Start { .. } | Command::StartTask { .. }) => {
                let (options, target, expected) = match command {
                    Command::Start { options } => (options, None, None),
                    Command::StartTask {
                        options,
                        project_id,
                        expected_runtime_id,
                    } => (options, Some(project_id), expected_runtime_id),
                    _ => unreachable!(),
                };
                let provider: ProviderKind = decode_enum(&options.provider)?;
                anyhow::ensure!(
                    !runtime_id.is_nil() && !session_id.is_nil(),
                    "a task and runtime identity are required"
                );
                anyhow::ensure!(
                    !self.settings.get().disabled_providers.contains(&provider),
                    "provider is disabled"
                );
                let mut options = DriverStartOptions {
                    binary: options.binary,
                    cwd: options.cwd,
                    mode: decode_enum(&options.mode)?,
                    model: options.model,
                    reasoning_effort: options.reasoning_effort,
                    service_tier: options.service_tier,
                    context_window: options.context_window,
                    agent_preset: options.agent_preset,
                    computer_use_enabled: options.computer_use_enabled,
                    provider_cursor: options
                        .provider_cursor
                        .map(serde_json::from_value)
                        .transpose()
                        .context("daemon received an invalid provider cursor")?,
                };
                if self.tasks.removed_session_ids.lock().contains(&session_id) {
                    bail!("the session was removed")
                }
                anyhow::ensure!(
                    provider.access_modes().contains(&options.mode),
                    "{} requires explicit Full Access",
                    provider.display_name()
                );
                self.tasks.settle_stalled(session_id, None)?;
                // A racing attach must not silently inherit privileges, or
                // silently turn a requested Computer Use start into chat.
                options.computer_use_enabled &= provider.supports_computer_use();
                if options.computer_use_enabled {
                    events.require_computer(false)?;
                }
                let workspace = target
                    .map(|project_id| {
                        self.resolve_runtime_target(session_id, project_id, provider, &mut options)
                    })
                    .transpose()?;
                let previous_id = self
                    .tasks
                    .sessions
                    .lock()
                    .get(&session_id)
                    .map(|(id, _)| *id);
                if let Some(expected) = expected.filter(|_| previous_id != Some(runtime_id)) {
                    anyhow::ensure!(
                        previous_id == Some(expected),
                        "the runtime changed before restart"
                    );
                } else if let (Some(project), Some(active)) = (target, previous_id) {
                    self.tasks
                        .check_attachment(session_id, project, provider, &options)?;
                    let driver = self
                        .tasks
                        .sessions
                        .lock()
                        .get(&session_id)
                        .context("runtime changed")?
                        .1
                        .clone();
                    self.tasks.observe_runtime(session_id, &events);
                    return Ok(ResponsePayload::SessionRuntime {
                        runtime_id: Some(active),
                        supports_steer: driver.supports_steer(),
                        pending_challenges: Some(self.tasks.pending_challenges(session_id)),
                        subagents: self.tasks.subagent_snapshot(session_id, active, &events)?,
                    });
                }
                if options.computer_use_enabled {
                    anyhow::ensure!(
                        crate::computer_use::host_available()
                            && self.settings.get().computer_use_enabled,
                        "Computer Use is disabled or unavailable on this host"
                    );
                    #[cfg(target_os = "macos")]
                    {
                        let permissions = crate::computer_use::probe_permissions(false)?;
                        anyhow::ensure!(
                            permissions.screen_recording && permissions.accessibility,
                            "Computer Use requires host Screen Recording and Accessibility access"
                        );
                    }
                }
                // Resolve from the daemon's current configuration, including
                // legacy requests carrying a stale executable path.
                options.binary = self.provider_binary(provider)?;
                let identity = target
                    .map(|_| runtime_start::WorkspaceIdentity::read(&options.cwd))
                    .transpose()?;
                if let Some(previous_id) = previous_id {
                    self.tasks.check_restart(session_id, target.is_none())?;
                    if previous_id == runtime_id {
                        bail!("runtime is already running; attach to it instead");
                    }
                }
                // Only fresh launches consume a generation. Reserve before
                // closing the old provider so a delayed retry cannot evict it.
                self.tasks
                    .task_store
                    .reserve_runtime(session_id, runtime_id)?;
                if previous_id.is_some() {
                    self.tasks.interrupt_active(session_id)?;
                    self.tasks.forget(session_id);
                    let previous = self.tasks.sessions.lock().remove(&session_id);
                    drop(previous);
                }
                // The old provider can't publish another frame under this
                // session gate. Only now may its subscribers observe an exit.
                let start = events.begin_runtime();
                let (wake, _wake_events) = smol::channel::bounded(1);
                let (event_sender, event_receiver) = driver::bounded_event_channel(wake, 1024);
                let started = std::time::Instant::now();
                let queue_changed = self.tasks.seed(session_id, provider, &options);
                if let (Some(project_id), Some(workspace), Some(identity)) =
                    (target, workspace, identity)
                {
                    self.tasks
                        .set_workspace(session_id, project_id, workspace, identity);
                }
                self.tasks.observe_runtime(session_id, &events);
                let start_failed = |operation, error: &anyhow::Error| {
                    self.tasks.forget(session_id);
                    let mut record = launcher_diagnostics::Event::scoped(
                        "provider.driver_start_failed",
                        session_id,
                        runtime_id,
                    );
                    record.request = Some(request.request_id);
                    record.provider = Some(provider.id());
                    record.operation = Some(operation);
                    record.elapsed_ms = Some(started.elapsed().as_millis() as u64);
                    record.classify_error_only(error.root_cause());
                    record.error();
                };
                let handle = driver::start_local(provider, options, event_sender)
                    .inspect_err(|error| start_failed("start_local", error))?;
                let mut metric = launcher_diagnostics::Event::scoped(
                    "provider.driver_started",
                    session_id,
                    runtime_id,
                );
                metric.provider = Some(provider.id());
                metric.request = Some(request.request_id);
                metric.elapsed_ms = Some(started.elapsed().as_millis() as u64);
                metric.emit();
                let supports_steer = handle.supports_steer();
                let quota = Arc::clone(&self.quota);
                let tasks = Arc::downgrade(&self.tasks);
                std::thread::Builder::new()
                    .name(format!("launcher-daemon-events-{session_id}"))
                    .spawn(move || {
                        Authority::forward(
                            tasks,
                            session_id,
                            runtime_id,
                            provider,
                            (event_receiver, queue_changed),
                            quota,
                            events,
                        )
                    })
                    .context("could not start daemon event forwarding thread")
                    .inspect_err(|error| start_failed("start_forwarder", error))?;
                self.tasks
                    .sessions
                    .lock()
                    .insert(session_id, (runtime_id, handle));
                start.commit();
                Ok(ResponsePayload::Started { supports_steer })
            }
            Command::ApplyOptions { options } => {
                self.tasks.apply_options(session_id, runtime_id, options)
            }
            command @ Command::Steer {
                submission: Some(_),
                ..
            } => self
                .tasks
                .steer(session_id, runtime_id, request.request_id, command, &events),
            Command::Steer { prompt, .. } => {
                self.tasks.legacy_steer(session_id, runtime_id, prompt)
            }
            ref command @ Command::Prompt { .. } => {
                self.tasks
                    .submit(session_id, runtime_id, request.request_id, command, &events)
            }
            Command::Cancel
            | Command::CancelTurn { .. }
            | Command::Respond { .. }
            | Command::RespondUserInput { .. }
            | Command::Fork { .. } => self.tasks.control(
                session_id,
                runtime_id,
                request.request_id,
                request.command,
                &events,
            ),
            Command::CloseSession => {
                self.tasks.settle_stalled(session_id, Some(runtime_id))?;
                if self
                    .tasks
                    .sessions
                    .lock()
                    .get(&session_id)
                    .is_some_and(|(rid, _)| *rid == runtime_id)
                {
                    // A release from an obsolete preparation can arrive after
                    // another device submitted the next turn to this runtime.
                    if self.tasks.managed_runtime(session_id) {
                        self.tasks.check_restart(session_id, false)?;
                    }
                    self.tasks.interrupt_active(session_id)?;
                }
                let removed = {
                    let mut sessions = self.tasks.sessions.lock();
                    sessions
                        .get(&session_id)
                        .is_some_and(|(active_runtime_id, _)| *active_runtime_id == runtime_id)
                        .then(|| sessions.remove(&session_id))
                        .flatten()
                };
                if removed.is_some() {
                    self.tasks.forget(session_id);
                }
                drop(removed);
                Ok(ResponsePayload::Ack)
            }
            command => {
                let driver = {
                    let sessions = self.tasks.sessions.lock();
                    let (active_runtime_id, driver) = sessions
                        .get(&session_id)
                        .ok_or_else(|| anyhow!("daemon session {session_id} is not running"))?;
                    if *active_runtime_id != runtime_id {
                        bail!(
                            "daemon session {session_id} belongs to runtime {active_runtime_id}, not {runtime_id}"
                        );
                    }
                    driver.clone()
                };
                if matches!(command, Command::Goal { .. }) {
                    self.tasks.validate_workspace(session_id)?;
                }
                if let Command::StopBackgroundWork { key, control_id } = &command {
                    let key: crate::model::BackgroundWorkKey = serde_json::from_value(key.clone())?;
                    if key.kind == crate::model::BackgroundWorkKind::Subagent
                        && !self.tasks.can_stop_subagent(session_id, &key, control_id)
                    {
                        // A stale client command is not an event in the new
                        // turn. Report it only to the requesting connection.
                        bail!("{}", tr!("background.stop_not_running"));
                    }
                }
                handle_driver_command(&driver, command)
            }
        }
    }
}

impl Backend for LauncherBackend {
    fn store_id(&self) -> Option<Uuid> {
        Some(self.store_id)
    }

    fn computer_host(&self) -> Option<Uuid> {
        self.computer_host
    }

    fn manages_runtime_start(&self) -> bool {
        true
    }

    fn handle(&self, request: Request, events: EventSink) -> anyhow::Result<ResponsePayload> {
        self.discovery.run(request, |request| {
            // Grant revocation and privileged process creation must never
            // cross. Acquire this lock before taking any session gates.
            let _change = matches!(
                request.command,
                Command::SetComputerUse { .. } | Command::RevokeComputerApp { .. }
            )
            .then(|| self.computer_guard.write());
            let _start = matches!(
                request.command,
                Command::Start { .. } | Command::StartTask { .. } | Command::InviteComputerUse
            )
            .then(|| self.computer_guard.read());
            anyhow::ensure!(
                _change.is_none() || request.session_id.is_nil(),
                "host controls cannot target a task"
            );
            self.tasks
                .with_session_access(request, |request| self.execute_request(request, events))
        })
    }

    fn start_background_tasks(
        &self,
        notify_quota: QuotaNotifier,
        shutdown: Arc<AtomicBool>,
        enable_quota_scheduler: bool,
    ) {
        self.quota.set_notifier(notify_quota);
        if enable_quota_scheduler {
            Arc::clone(&self.quota).start_scheduler(shutdown);
        }
    }

    fn sweep_assets(&self) {
        self.tasks.task_store.blob_sweep()();
    }

    fn maintenance_blockers(&self) -> Vec<(&'static str, usize)> {
        let mut counts = self.tasks.blockers();
        counts.push(("activeTerminals", self.terminals.active()));
        counts.push(("providerUpdates", self.updating_providers.len()));
        counts.retain(|(_, count)| *count > 0);
        counts
    }

    fn shutdown(&self) {
        let sessions = std::mem::take(&mut *self.tasks.sessions.lock());
        drop(sessions);
        self.terminals.shutdown();
    }
}

fn session_projection_precedes(
    existing: &AgentSession,
    incoming: &AgentSession,
    active_runtime_id: Option<Uuid>,
) -> bool {
    let existing_cursor = existing.runtime_event_cursor;
    let incoming_cursor = incoming.runtime_event_cursor;
    if let Some(active_runtime_id) = active_runtime_id {
        let existing_is_active =
            existing_cursor.is_some_and(|cursor| cursor.runtime_id == active_runtime_id);
        let incoming_is_active =
            incoming_cursor.is_some_and(|cursor| cursor.runtime_id == active_runtime_id);
        if existing_is_active != incoming_is_active {
            return existing_is_active;
        }
    }
    match (existing_cursor, incoming_cursor) {
        (Some(existing), Some(incoming))
            if existing.runtime_id == incoming.runtime_id && existing.epoch == incoming.epoch =>
        {
            incoming.sequence < existing.sequence
        }
        (Some(_), None) if existing.status.is_busy() => true,
        _ => incoming.updated_at < existing.updated_at,
    }
}

fn queue_ids(session: &AgentSession) -> Vec<Uuid> {
    session.queued_messages.iter().map(|q| q.id).collect()
}

fn acknowledged_queue(session: &AgentSession, submitted: &HashSet<Uuid>) -> Vec<Uuid> {
    session
        .queued_messages
        .iter()
        .filter(|m| submitted.contains(&m.id))
        .map(|m| m.id)
        .collect()
}

/// The projection the connection used to edit its queue. Streaming can
/// advance the durable cursor between an enqueue and a cancellation.
#[derive(Clone, Copy)]
pub(crate) struct QueueVersion {
    turn: Uuid,
    cursor: crate::model::RuntimeEventCursor,
    updated_at: u64,
}

impl QueueVersion {
    fn hydrated(session: &AgentSession) -> Option<Self> {
        Some(Self {
            turn: session.active_turn_id()?,
            cursor: session.runtime_event_cursor?,
            updated_at: session.updated_at,
        })
    }

    fn for_save(
        existing: &AgentSession,
        incoming: &AgentSession,
        runtime: Option<Uuid>,
    ) -> Option<Self> {
        let turn = incoming.active_turn_id()?;
        let mut cursor = existing.runtime_event_cursor?;
        if existing.turns.last()?.id != turn || runtime != Some(cursor.runtime_id) {
            return None;
        }
        // A client can queue before it sees the first frame. Associate
        // this with the active turn's runtime, never a future generation.
        cursor.sequence = match incoming.runtime_event_cursor {
            None => 0,
            Some(c) if c.runtime_id == cursor.runtime_id && c.epoch == cursor.epoch => c.sequence,
            Some(_) => return None,
        };
        Some(Self {
            turn,
            cursor,
            updated_at: incoming.updated_at,
        })
    }

    fn same_turn(self, old: Self) -> bool {
        self.turn == old.turn
            && self.cursor.runtime_id == old.cursor.runtime_id
            && self.cursor.epoch == old.cursor.epoch
    }

    fn covers(self, old: Self) -> bool {
        self.cursor.sequence >= old.cursor.sequence && self.updated_at >= old.updated_at
    }
}

/// A v9 snapshot cannot express the difference between "removed" and
/// "never read". Only the first is a deletion. Existing queue identities
/// retain their committed content and order. Newly submitted identities are
/// appended in request order. An authoritative Prompt consumes its own ID
/// transactionally; legacy projections may carry that submission directly.
fn protect_unobserved_queue(
    existing: &AgentSession,
    incoming: &mut AgentSession,
    observed: &[Uuid],
    authoritative: bool,
) {
    use crate::model::MessageRole;
    let known: HashSet<_> = observed.iter().copied().collect();
    let submitted = std::mem::take(&mut incoming.queued_messages);
    let requested: HashSet<_> = submitted.iter().map(|q| q.id).collect();
    let mut included = HashSet::new();
    let consumed = |id: Uuid| {
        existing
            .messages
            .iter()
            .any(|m| m.id == id && m.role == MessageRole::User)
            || (!authoritative
                && incoming
                    .messages
                    .iter()
                    .any(|m| m.id == id && m.role == MessageRole::User))
    };
    for item in &existing.queued_messages {
        if (requested.contains(&item.id) || !known.contains(&item.id))
            && included.insert(item.id)
            && !consumed(item.id)
        {
            incoming.queued_messages.push(item.clone());
        }
    }
    for item in submitted {
        if included.insert(item.id) && !consumed(item.id) {
            incoming.queued_messages.push(item);
        }
    }
}

fn merge_skeleton_metadata(existing: &mut AgentSession, incoming: AgentSession) {
    if incoming.updated_at >= existing.updated_at {
        existing.title = incoming.title;
        if incoming.auto_title.is_some() {
            existing.auto_title = incoming.auto_title;
        }
        existing.updated_at = incoming.updated_at;
    }
}

/// A v9 client can still edit presentation, options and the follow-up queue.
/// Its local assistant IDs, turn statuses and cursor are never authoritative.
fn merge_legacy_projection(
    existing: &AgentSession,
    incoming: AgentSession,
    retired: bool,
    head: &crate::persistence::journal::Head,
    confirmed_edit: bool,
) -> Option<AgentSession> {
    // Clone on the first accepted change, not on every stream echo.
    let mut changed = None;
    let current = match (
        &existing.runtime_event_cursor,
        &incoming.runtime_event_cursor,
    ) {
        (Some(saved), Some(client)) => {
            saved.epoch == client.epoch
                && saved.runtime_id == client.runtime_id
                && client.sequence >= saved.sequence
        }
        (None, None) => true,
        _ => false,
    };
    for message in &incoming.messages {
        if message.role != crate::model::MessageRole::User
            || (message.attachments.is_empty() && message.display_content.is_none())
        {
            continue;
        }
        // User-facing presentation may arrive after an accepted prompt.
        // A stale writer cannot replace an already installed presentation.
        if let Some(index) = existing.messages.iter().position(|m| {
            m.id == message.id
                && m.role == message.role
                && m.content == message.content
                && m.attachments.is_empty()
                && m.display_content.is_none()
        }) {
            let saved = &mut changed.get_or_insert_with(|| existing.clone()).messages[index];
            saved.attachments.clone_from(&message.attachments);
            saved.display_content.clone_from(&message.display_content);
        }
    }
    let stale = incoming.updated_at < existing.updated_at;
    let confirmed_edit = confirmed_edit && !retired && !head.explicit_queue;
    if stale && !confirmed_edit && !queued_during_latest_turn(existing, &incoming) {
        return changed;
    }
    // A compare-and-swap edit can share the very same second and delivery
    // cursor as a client echo. The acknowledged edit wins that tie.
    if !stale
        && current
        && !retired
        && (!head.explicit_edit || incoming.updated_at > existing.updated_at)
        && (existing.title != incoming.title
            || existing.workspace != incoming.workspace
            || existing.model != incoming.model
            || existing.runtime_mode != incoming.runtime_mode
            || existing.reasoning_effort != incoming.reasoning_effort
            || existing.service_tier != incoming.service_tier
            || existing.context_window != incoming.context_window)
    {
        let saved = changed.get_or_insert_with(|| existing.clone());
        saved.title = incoming.title;
        saved.workspace = incoming.workspace;
        saved.model = incoming.model;
        saved.runtime_mode = incoming.runtime_mode;
        saved.reasoning_effort = incoming.reasoning_effort;
        saved.service_tier = incoming.service_tier;
        saved.context_window = incoming.context_window;
        saved.updated_at = incoming.updated_at;
    }
    if existing.queued_messages.is_empty() && incoming.queued_messages.is_empty() {
        return changed;
    }
    let mut queue = incoming.queued_messages;
    queue.retain(|q| {
        !existing.messages.iter().any(|m| m.id == q.id)
            && !existing
                .pending_steers
                .iter()
                .flatten()
                .any(|m| m.id == q.id)
    });
    if confirmed_edit
        || (!stale
            && current
            && !retired
            && (!head.explicit_queue || incoming.updated_at > existing.updated_at))
    {
        let same = existing.queued_messages.len() == queue.len()
            && existing.queued_messages.iter().zip(&queue).all(|(a, b)| {
                a.id == b.id
                    && a.content == b.content
                    && a.display_content == b.display_content
                    && a.attachments == b.attachments
                    && a.created_at == b.created_at
            });
        if !same {
            let saved = changed.get_or_insert_with(|| existing.clone());
            saved.queued_messages = queue;
            saved.updated_at = saved.updated_at.max(incoming.updated_at);
        }
    } else {
        for queued in queue {
            if !existing.queued_messages.iter().any(|m| m.id == queued.id) {
                let saved = changed.get_or_insert_with(|| existing.clone());
                saved.queued_messages.push(queued);
                saved.updated_at = saved.updated_at.max(incoming.updated_at);
            }
        }
    }
    changed
}

// Streaming updates can overtake a save in transit. A client composing
// during this very turn may add IDs even after the last delta or completion.
// Never use a stale snapshot to cancel entries, or revive an older turn.
fn queued_during_latest_turn(existing: &AgentSession, incoming: &AgentSession) -> bool {
    !incoming.queued_messages.is_empty()
        && incoming
            .active_turn_id()
            .is_some_and(|id| existing.turns.last().is_some_and(|turn| turn.id == id))
}

fn merge_stale_session_metadata(existing: &mut AgentSession, incoming: AgentSession) {
    if incoming.updated_at >= existing.updated_at {
        existing.title = incoming.title;
        existing.auto_title = incoming.auto_title;
        existing.workspace = incoming.workspace;
        existing.provider = incoming.provider;
        existing.model = incoming.model;
        existing.runtime_mode = incoming.runtime_mode;
        existing.reasoning_effort = incoming.reasoning_effort;
        existing.service_tier = incoming.service_tier;
        existing.context_window = incoming.context_window;
        existing.agent_preset = incoming.agent_preset;
        existing.thread_goal = incoming.thread_goal;
        existing.updated_at = incoming.updated_at;
        existing.last_reply_at = incoming.last_reply_at.or(existing.last_reply_at);
    } else if !queued_during_latest_turn(existing, &incoming) {
        return;
    }
    for queued in incoming.queued_messages {
        if !existing
            .queued_messages
            .iter()
            .any(|candidate| candidate.id == queued.id)
        {
            existing.queued_messages.push(queued);
        }
    }
}

impl LauncherBackend {
    /// Fork a response using only daemon-host state.
    ///
    /// A browser must never reconstruct or persist this operation itself:
    /// provider-native sessions and the task database both
    /// belong to the daemon and may be on another machine.
    fn fork_session_from_response(
        &self,
        session_id: Uuid,
        turn_count: usize,
        expected_tail_id: Option<Uuid>,
        operation: &Operation,
    ) -> anyhow::Result<AgentSession> {
        let (source, cwd, fork_title) = {
            let mut state = self.tasks.task_state.lock();
            let source_index = state
                .sessions
                .iter()
                .position(|session| session.id == session_id)
                .ok_or_else(|| anyhow!("the source task is unavailable"))?;
            self.tasks
                .task_store
                .hydrate(&mut state.sessions[source_index])
                .context("could not load the source task")?;
            let source = state.sessions[source_index].clone();
            let project = state
                .projects
                .iter()
                .find(|project| project.id == source.project_id)
                .ok_or_else(|| anyhow!("the source task project is unavailable"))?;
            let cwd = source.workspace.path().unwrap_or(&project.path).to_owned();
            let fork_title = next_response_fork_title(
                source.display_title(),
                state
                    .sessions
                    .iter()
                    .filter(|session| session.project_id == source.project_id)
                    .map(AgentSession::display_title),
            );
            (source, cwd, fork_title)
        };

        validate_history_tail(&source, expected_tail_id)?;
        validate_response_fork(&source, turn_count)?;
        let provider_turn_count = source
            .turns
            .iter()
            .take(turn_count)
            .filter(|turn| turn.provider_turn_started)
            .count();
        let turns_to_remove = source.provider_turns_after(turn_count);
        self.tasks.task_store.begin_external(operation)?;
        let (provider_cursor, message_ids) = self.fork_provider_response(
            &source,
            &cwd,
            &fork_title,
            turn_count,
            provider_turn_count,
            turns_to_remove,
        )?;
        let mut forked = source
            .fork_through_turn(turn_count, provider_cursor, &fork_title)
            .ok_or_else(|| anyhow!("the selected response cannot be copied"))?;
        if !message_ids.is_empty() {
            for turn in &mut forked.turns {
                if let Some(message_id) = turn.provider_resume_at.as_mut()
                    && let Some(remapped) = message_ids.get(message_id)
                {
                    *message_id = remapped.clone();
                }
            }
        }

        self.publish_fork(&source, &forked, operation)
            .with_context(|| {
                format!(
                    "could not persist fork {}. Check the provider fork before trying again",
                    forked.id
                )
            })?;
        Ok(forked)
    }

    fn publish_fork(
        &self,
        source: &AgentSession,
        forked: &AgentSession,
        operation: &Operation,
    ) -> anyhow::Result<()> {
        let pinned = self.tasks.sessions.lock().keys().copied().collect();
        let mut state = self.tasks.task_state.lock();
        if !state.sessions.iter().any(|s| s.id == source.id) {
            bail!("the source task was removed during the fork");
        }
        let projects = state.projects.clone();
        self.tasks.task_store.update_with_change(
            &mut state,
            projects,
            vec![forked.clone()],
            None,
            Some(&crate::persistence::journal::Change {
                session_id: forked.id,
                expected: None,
                payload: "{}",
                kind: "fork",
                operation: Some(operation),
                terminal: false,
            }),
        )?;
        trim_resident_transcripts(&mut state, &pinned);
        Ok(())
    }

    fn fork_provider_response(
        &self,
        source: &AgentSession,
        cwd: &Path,
        fork_title: &str,
        turn_count: usize,
        provider_turn_count: usize,
        turns_to_remove: usize,
    ) -> anyhow::Result<(ProviderResumeCursor, HashMap<String, String>)> {
        match source.provider {
            ProviderKind::Claude => {
                let Some(ProviderResumeCursor::Claude { session_id, .. }) =
                    source.provider_cursor.as_ref()
                else {
                    bail!("Claude's native session is unavailable");
                };
                let resume_at = source
                    .turns
                    .get(turn_count.saturating_sub(1))
                    .and_then(|turn| turn.provider_resume_at.clone());
                let fork = fork_provider_session(ProviderSessionForkRequest::Claude {
                    session_id: session_id.clone(),
                    resume_at,
                    turn_count: provider_turn_count,
                    title: fork_title.to_owned(),
                })?;
                Ok((fork.cursor, fork.message_ids))
            }
            ProviderKind::Codex
            | ProviderKind::DeepSeek
            | ProviderKind::OhMyPi
            | ProviderKind::Pi => Ok((
                self.fork_response_with_driver(source, cwd, turns_to_remove)?,
                HashMap::new(),
            )),
            ProviderKind::Antigravity => {
                let fork = fork_provider_session(ProviderSessionForkRequest::Antigravity {
                    source: source.clone(),
                    turn_count,
                })?;
                Ok((fork.cursor, HashMap::new()))
            }
            ProviderKind::Cursor => {
                let fork = fork_provider_session(ProviderSessionForkRequest::Cursor {
                    source: source.clone(),
                    turn_count,
                })?;
                Ok((fork.cursor, HashMap::new()))
            }
            ProviderKind::Amp => {
                let Some(ProviderResumeCursor::Amp {
                    thread_id,
                    fork_context,
                }) = source.provider_cursor.as_ref()
                else {
                    bail!("Amp's native thread is unavailable");
                };
                let fork = fork_provider_session(ProviderSessionForkRequest::Amp {
                    binary: self.provider_binary(ProviderKind::Amp)?,
                    cwd: cwd.to_owned(),
                    thread_id: thread_id.clone(),
                    fork_context: fork_context.clone(),
                    turn_count: provider_turn_count,
                })?;
                Ok((fork.cursor, HashMap::new()))
            }
            ProviderKind::OpenCode => {
                let Some(ProviderResumeCursor::OpenCode { session_id, .. }) =
                    source.provider_cursor.as_ref()
                else {
                    bail!("OpenCode's native session is unavailable");
                };
                // No cwd: a session carries its own `location`, so there is no
                // server working directory to fork against.
                let fork = fork_provider_session(ProviderSessionForkRequest::OpenCode {
                    binary: self.provider_binary(ProviderKind::OpenCode)?,
                    session_id: session_id.clone(),
                    turn_count: provider_turn_count,
                })?;
                Ok((fork.cursor, HashMap::new()))
            }
            ProviderKind::Grok => {
                let Some(ProviderResumeCursor::Grok { session_id }) =
                    source.provider_cursor.as_ref()
                else {
                    bail!("Grok Build's native session is unavailable");
                };
                let fork = fork_provider_session(ProviderSessionForkRequest::Grok {
                    binary: self.provider_binary(ProviderKind::Grok)?,
                    cwd: cwd.to_owned(),
                    session_id: session_id.clone(),
                    turn_count: provider_turn_count,
                })?;
                Ok((fork.cursor, HashMap::new()))
            }
            // Unreachable through the UI, which hides branching for providers
            // that answer `supports_conversation_fork` with false.
            ProviderKind::Fx | ProviderKind::Kimi => {
                bail!(
                    "{} cannot branch a conversation at a turn",
                    source.provider.display_name()
                )
            }
        }
    }

    // A provider may take seconds to answer. Release the global sessions
    // map before any wait, retaining only the selected driver's handle.
    fn history_driver(&self, id: Uuid) -> Option<driver::DriverHandle> {
        self.tasks
            .sessions
            .lock()
            .get(&id)
            .map(|(_, driver)| driver.clone())
    }

    fn fork_response_with_driver(
        &self,
        source: &AgentSession,
        cwd: &Path,
        turns_to_remove: usize,
    ) -> anyhow::Result<ProviderResumeCursor> {
        if let Some(driver) = self.history_driver(source.id) {
            return driver.fork(turns_to_remove);
        }

        match source.provider {
            ProviderKind::Codex
                if !matches!(
                    source.provider_cursor.as_ref(),
                    Some(ProviderResumeCursor::Codex { .. })
                ) =>
            {
                bail!("Codex's native thread is unavailable");
            }
            ProviderKind::DeepSeek
                if !matches!(
                    source.provider_cursor.as_ref(),
                    Some(ProviderResumeCursor::DeepSeek { .. })
                ) =>
            {
                bail!("DeepSeek Harness's native session is unavailable");
            }
            ProviderKind::Pi
                if !matches!(
                    source.provider_cursor.as_ref(),
                    Some(ProviderResumeCursor::Pi {
                        session_file: Some(_),
                        ..
                    })
                ) =>
            {
                bail!("Pi's native session file is unavailable");
            }
            ProviderKind::OhMyPi
                if !matches!(
                    source.provider_cursor.as_ref(),
                    Some(ProviderResumeCursor::OhMyPi {
                        session_file: Some(_),
                        ..
                    })
                ) =>
            {
                bail!("Oh My Pi's native session file is unavailable");
            }
            _ => {}
        }

        let event_sender = driver::detached_events();
        let driver = driver::start_local(
            source.provider,
            DriverStartOptions {
                binary: self.provider_binary(source.provider)?,
                cwd: cwd.to_owned(),
                mode: source.runtime_mode,
                model: source.model.clone(),
                reasoning_effort: source.reasoning_effort.clone(),
                service_tier: source.service_tier.clone(),
                context_window: source.context_window.clone(),
                agent_preset: source.agent_preset.clone(),
                computer_use_enabled: false,
                provider_cursor: source.provider_cursor.clone(),
            },
            event_sender,
        )?;
        driver.fork(turns_to_remove)
    }

    fn provider_binary(&self, provider: ProviderKind) -> anyhow::Result<PathBuf> {
        ensure_shell_environment();
        let settings = self.settings.get();
        let binary_override = settings
            .provider_binary_overrides
            .get(&provider)
            .map(String::as_str);
        crate::model::provider_probe(provider, binary_override)
            .path
            .ok_or_else(|| anyhow!("{} is not installed on the daemon", provider.display_name()))
    }
}

fn validate_history_tail(source: &AgentSession, expected: Option<Uuid>) -> anyhow::Result<()> {
    if let Some(expected) = expected
        && source.turns.last().map(|t| t.id) != Some(expected)
    {
        bail!("session history changed on another client; refresh before editing");
    }
    Ok(())
}

fn validate_response_fork(source: &AgentSession, turn_count: usize) -> anyhow::Result<()> {
    if !matches!(source.status, SessionStatus::Idle | SessionStatus::Failed) {
        bail!("stop the task before forking a response");
    }
    let cursor = source
        .provider_cursor
        .as_ref()
        .ok_or_else(|| anyhow!("the provider conversation is unavailable"))?;
    if cursor.provider() != source.provider {
        bail!("the provider conversation does not match this task");
    }
    if source
        .turns
        .get(turn_count.saturating_sub(1))
        .is_none_or(|turn| turn.turn_count != turn_count || !turn.provider_turn_started)
    {
        bail!("the selected response cannot be forked");
    }
    Ok(())
}

fn numbered_title_suffix(title: &str) -> Option<(&str, usize)> {
    let (base, suffix) = title.rsplit_once(" (")?;
    let number = suffix.strip_suffix(')')?.parse().ok()?;
    (!base.is_empty() && number >= 2).then_some((base, number))
}

fn next_response_fork_title<'a>(
    source_title: &str,
    existing_titles: impl IntoIterator<Item = &'a str>,
) -> String {
    let existing_titles = existing_titles.into_iter().collect::<Vec<_>>();
    let base = numbered_title_suffix(source_title)
        .filter(|(base, _)| existing_titles.iter().any(|title| title == base))
        .map_or(source_title, |(base, _)| base);
    let highest_number = existing_titles
        .iter()
        .filter_map(|title| {
            if *title == base {
                Some(1)
            } else {
                numbered_title_suffix(title)
                    .filter(|(candidate_base, _)| *candidate_base == base)
                    .map(|(_, number)| number)
            }
        })
        .max()
        .unwrap_or(1);
    format!("{base} ({})", highest_number.saturating_add(1).max(2))
}

fn fork_provider_session(
    request: ProviderSessionForkRequest,
) -> anyhow::Result<ProviderSessionFork> {
    use crate::model::ProviderResumeCursor;

    let (cursor, message_ids, source_resume_at) = match request {
        ProviderSessionForkRequest::Claude {
            session_id,
            resume_at,
            turn_count,
            title,
        } => {
            let source_resume_at = resume_at.map(Ok).unwrap_or_else(|| {
                crate::claude_session::message_id_for_turn(&session_id, turn_count)
            })?;
            let fork =
                crate::claude_session::fork_session_at(&session_id, &source_resume_at, &title)?;
            let fork_resume_at = fork
                .message_ids
                .get(&source_resume_at)
                .cloned()
                .ok_or_else(|| anyhow!("Claude fork did not include its target message"))?;
            (
                ProviderResumeCursor::Claude {
                    session_id: fork.session_id,
                    resume_at: Some(fork_resume_at),
                },
                fork.message_ids,
                Some(source_resume_at),
            )
        }
        ProviderSessionForkRequest::Amp {
            binary,
            cwd,
            thread_id,
            fork_context,
            turn_count,
        } => (
            crate::amp_session::fork_session_at_turn(
                &binary,
                &cwd,
                &thread_id,
                fork_context.as_deref(),
                turn_count,
            )?,
            HashMap::new(),
            None,
        ),
        ProviderSessionForkRequest::Antigravity { source, turn_count } => (
            crate::cursor_session::fork_antigravity_session_at_turn(&source, turn_count)?,
            HashMap::new(),
            None,
        ),
        ProviderSessionForkRequest::Cursor { source, turn_count } => (
            crate::cursor_session::fork_session_at_turn(&source, turn_count)?,
            HashMap::new(),
            None,
        ),
        ProviderSessionForkRequest::OpenCode {
            binary,
            session_id,
            turn_count,
        } => (
            crate::opencode_session::fork_session_at_turn(&binary, &session_id, turn_count)?,
            HashMap::new(),
            None,
        ),
        ProviderSessionForkRequest::Grok {
            binary,
            cwd,
            session_id,
            turn_count,
        } => (
            crate::grok_session::fork_session_at_turn(&binary, &cwd, &session_id, turn_count)?,
            HashMap::new(),
            None,
        ),
    };
    Ok(ProviderSessionFork {
        cursor,
        message_ids,
        source_resume_at,
    })
}

fn handle_driver_command(
    driver: &DriverHandle,
    command: Command,
) -> anyhow::Result<ResponsePayload> {
    match command {
        Command::Prompt { prompt, .. } => driver.prompt(prompt),
        Command::Steer { prompt, .. } => driver.steer(prompt),
        Command::Cancel | Command::CancelTurn { .. } => driver.cancel(),
        Command::CancelComputerUse => driver.cancel_computer_use(),
        Command::RefreshBackgroundWork => driver.refresh_background_work(),
        Command::StopBackgroundWork { key, control_id } => {
            driver.stop_background_work(
                serde_json::from_value(key).context("invalid background-work key")?,
                control_id,
            );
        }
        Command::Respond {
            request_id,
            option_id,
        } => driver.respond(request_id, option_id),
        Command::RespondUserInput {
            request_id,
            answers,
        } => driver.respond_user_input(request_id, answers),
        Command::Goal { operation } => driver.goal(operation),
        Command::RenameSession { title } => driver.rename(title),
        Command::RunComputerTool { request } => {
            driver.run_computer_tool(crate::computer_use::ComputerToolRequest {
                call_id: request.call_id,
                tool: request.tool,
                arguments: request.arguments,
            });
        }
        Command::RejectComputerTool { request, reason } => {
            driver.reject_computer_tool(
                crate::computer_use::ComputerToolRequest {
                    call_id: request.call_id,
                    tool: request.tool,
                    arguments: request.arguments,
                },
                reason,
            );
        }
        Command::ApplyOptions { .. } => bail!("settings require an active session"),
        Command::Fork { turns_to_remove } => {
            let cursor = Some(serde_json::to_value(driver.fork(turns_to_remove)?)?);
            return Ok(ResponsePayload::Cursor { cursor });
        }
        Command::AttachSession
        | Command::Start { .. }
        | Command::StartTask { .. }
        | Command::ReadRuntimeOptions
        | Command::SetComputerUse { .. }
        | Command::AuthorizeComputerUse { .. }
        | Command::RevokeComputerApp { .. }
        | Command::InviteComputerUse
        | Command::WatchComputerUse { .. }
        | Command::StopComputerUse { .. }
        | Command::GetSettings
        | Command::PatchSettings { .. }
        | Command::UpdateSettings { .. }
        | Command::SetLocale { .. }
        | Command::UpdateProviderClient { .. }
        | Command::CancelProviderUpdate { .. }
        | Command::RefreshProviderModels { .. }
        | Command::InspectProvider { .. }
        | Command::ReadProviderSkill { .. }
        | Command::UpsertProviderSkill { .. }
        | Command::DeleteProviderSkill { .. }
        | Command::ReadProviderMcp { .. }
        | Command::UpsertProviderMcp { .. }
        | Command::DeleteProviderMcp { .. }
        | Command::SetProviderMcpEnabled { .. }
        | Command::ProbeProvider { .. }
        | Command::LoadQuotaHistory { .. }
        | Command::FetchPlanUsage { .. }
        | Command::ProbeComputerPermissions { .. }
        | Command::LoadUsageHistory { .. }
        | Command::LoadTaskState
        | Command::SaveTaskState { .. }
        | Command::SessionHead
        | Command::ReviewOperations
        | Command::ResolveOperation { .. }
        | Command::CommitSession { .. }
        | Command::RemoveSession
        | Command::HydrateSession { .. }
        | Command::ListSubagents { .. }
        | Command::ReadToolOutput { .. }
        | Command::ReadSubagentOutput { .. }
        | Command::SearchSessionMessages { .. }
        | Command::ListProviderSessions { .. }
        | Command::LoadProviderSession { .. }
        | Command::LoadComposerDrafts
        | Command::SaveComposerDrafts { .. }
        | Command::ApplyComposerDraftChanges { .. }
        | Command::CompareComposerDraftChanges { .. }
        | Command::StoreBlob { .. }
        | Command::Transfer { .. }
        | Command::ImportAttachment { .. }
        | Command::ImportPathAttachment { .. }
        | Command::ReadBlob { .. }
        | Command::ReadAttachment { .. }
        | Command::SweepBlobs
        | Command::ForkSessionFromResponse { .. }
        | Command::ForkProviderSession { .. }
        | Command::Workspace { .. }
        | Command::OpenTerminal { .. }
        | Command::CreateTerminal { .. }
        | Command::ListTerminals { .. }
        | Command::AttachTerminal { .. }
        | Command::DetachTerminal
        | Command::SetTerminalKeepAlive { .. }
        | Command::WriteTerminal { .. }
        | Command::ResizeTerminal { .. }
        | Command::CloseTerminal
        | Command::CloseSession => {
            bail!("daemon received a command in the wrong dispatch path")
        }
    }
    Ok(ResponsePayload::Ack)
}

use launcher_protocol::decode_enum;
pub use launcher_protocol::encode_enum;

/// Observes lifecycle boundaries on the forwarding thread. Text, reasoning
/// and tool payloads never cross into diagnostics. Only the first delta
/// of each provider turn produces a timing record.
#[derive(Default)]
struct ProviderTiming {
    started: Option<std::time::Instant>,
    awaiting_output: bool,
    awaiting_text: bool,
    awaiting_activity: bool,
    output_bytes: u64,
}

impl ProviderTiming {
    fn first_text(&self, event: Option<&DriverEvent>) -> bool {
        self.awaiting_text && matches!(event,Some(DriverEvent::TextDelta(s)) if !s.is_empty())
    }
    fn observe(
        &mut self,
        event: &DriverEvent,
        provider: crate::model::ProviderKind,
        session: Uuid,
        runtime: Uuid,
        submission: Option<(Uuid, std::time::Instant)>,
        cancelled: bool,
    ) -> Option<launcher_diagnostics::Event> {
        let turn = submission.map(|(turn, _)| turn);
        if self.first_text(Some(event)) {
            self.awaiting_text = false;
            let mut first =
                launcher_diagnostics::Event::scoped("provider.first_text", session, runtime);
            first.provider = Some(provider.id());
            first.turn = turn;
            first.elapsed_ms = self.started.map(|t| t.elapsed().as_millis() as u64);
            first.emit();
        }
        let mut elapsed = None;
        let mut cause = None;
        let mut exit_cause = None;
        let name = match event {
            DriverEvent::Connected { .. } => "provider.connected",
            // A parked provider can wake and announce the same turn again.
            DriverEvent::TurnStarted if self.started.is_some() => "provider.turn_continued",
            DriverEvent::TurnStarted => {
                elapsed = submission.map(|(_, time)| time.elapsed());
                self.started = Some(std::time::Instant::now());
                self.awaiting_output = true;
                self.awaiting_text = true;
                self.awaiting_activity = true;
                self.output_bytes = 0;
                "provider.turn_started"
            }
            DriverEvent::TextDelta(text) | DriverEvent::ReasoningDelta(text) => {
                self.output_bytes = self.output_bytes.saturating_add(text.len() as u64);
                if !self.awaiting_output || text.is_empty() {
                    return None;
                }
                self.awaiting_output = false;
                elapsed = self.started.map(|t| t.elapsed());
                "provider.first_output"
            }
            DriverEvent::Activity { .. } | DriverEvent::RichActivity(_)
                if self.awaiting_activity && self.awaiting_output =>
            {
                self.awaiting_activity = false;
                elapsed = self.started.map(|t| t.elapsed());
                "provider.first_activity"
            }
            DriverEvent::TurnFinished { success, summary } => {
                self.awaiting_output = false;
                self.awaiting_text = false;
                elapsed = self.started.take().map(|t| t.elapsed());
                if cancelled {
                    "provider.turn_cancelled"
                } else if *success {
                    "provider.turn_completed"
                } else {
                    cause = summary.as_deref();
                    "provider.turn_failed"
                }
            }
            DriverEvent::TurnParked => "provider.turn_parked",
            DriverEvent::Error(message) => {
                cause = Some(message.as_str());
                "provider.error"
            }
            DriverEvent::Permission { .. } => "provider.permission_requested",
            DriverEvent::UserInputRequested { .. } => "provider.input_requested",
            DriverEvent::ProcessExited => {
                elapsed = self.started.map(|time| time.elapsed());
                if self.started.is_some() || turn.is_some() {
                    exit_cause = Some(if cancelled {
                        "cancelled"
                    } else {
                        "turn_interrupted"
                    });
                }
                "provider.process_exited"
            }
            _ => return None,
        };
        let total_bytes = matches!(event, DriverEvent::TurnFinished { .. })
            .then(|| std::mem::take(&mut self.output_bytes));
        let source = match event {
            DriverEvent::ReasoningDelta(_) => Some("reasoning"),
            DriverEvent::TextDelta(_) => Some("text"),
            _ => None,
        };
        let mut record = launcher_diagnostics::Event::scoped(name, session, runtime);
        record.turn = turn;
        record.cause = exit_cause;
        record.output_bytes = total_bytes;
        record.source = source;
        record.provider = Some(provider.id());
        if let Some(message) = cause {
            if matches!(event, DriverEvent::TurnFinished { .. }) {
                // A failed turn's summary may itself be a provider response.
                record.classify_only(message);
            } else {
                record.describe(message);
            }
        }
        record.elapsed_ms = elapsed.map(|duration| duration.as_millis() as u64);
        Some(record)
    }
}

pub use launcher_protocol::event_from_wire;
use launcher_protocol::event_to_wire;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_registration_uses_one_host_identity_across_aliases() {
        let dir = std::env::temp_dir().join(format!("launcher-register-{}", Uuid::new_v4()));
        let path = dir.join("project");
        std::fs::create_dir_all(path.join("sub")).unwrap();
        let backend = LauncherBackend::new(
            DaemonSettingsStore::open(dir.join("settings.json")).unwrap(),
            StateStore::daemon(dir.join("app.db")),
        )
        .unwrap();
        let register = |path| {
            let response = backend
                .execute_request(
                    Request {
                        request_id: Uuid::new_v4(),
                        session_id: Uuid::nil(),
                        runtime_id: Uuid::nil(),
                        command: Command::Workspace {
                            operation: WorkspaceOperation::EnsureProject { path },
                        },
                    },
                    crate::server::fixture_sink(Uuid::nil(), Uuid::nil()),
                )
                .unwrap();
            let ResponsePayload::Workspace {
                result: WorkspaceResult::Project { project },
            } = response
            else {
                panic!()
            };
            project.id
        };
        std::thread::scope(|scope| {
            let first = scope.spawn(|| register(path.clone()));
            let second = register(path.join("sub").join(".."));
            assert_eq!(first.join().unwrap(), second);
        });
        assert_eq!(
            backend
                .tasks
                .task_state
                .lock()
                .projects
                .iter()
                .filter(|p| p.path == path.canonicalize().unwrap())
                .count(),
            1
        );
        drop(backend);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn task_saves_cannot_register_aliases_or_move_existing_tasks() {
        use crate::model::{Project, SessionWorkspace};
        let dir = std::env::temp_dir().join(format!("launcher-catalog-{}", Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("project/sub")).unwrap();
        let backend = LauncherBackend::new(
            DaemonSettingsStore::open(dir.join("settings.json")).unwrap(),
            StateStore::daemon(dir.join("app.db")),
        )
        .unwrap();
        let save = |projects, sessions| {
            backend.execute_request(
                Request {
                    request_id: Uuid::new_v4(),
                    session_id: Uuid::nil(),
                    runtime_id: Uuid::nil(),
                    command: Command::SaveTaskState {
                        projects,
                        live_session_ids: vec![],
                        sessions,
                        compact_ack: None,
                    },
                },
                crate::server::fixture_sink(Uuid::nil(), Uuid::nil()),
            )
        };
        let mut project = Project::from_path(dir.join("project"));
        project.name = "Untrusted name".into();
        project.created_at = 0;
        project.projectless = Some(true);
        let mut session = AgentSession::new(project.id, ProviderKind::Codex);
        session.begin_turn("hello");
        save(vec![project.clone()], vec![session.clone()]).unwrap();
        let alias = Project::from_path(dir.join("project/sub/.."));
        assert!(save(vec![alias], vec![]).is_err());
        let mut moved = session.clone();
        moved.project_id = Uuid::new_v4();
        assert!(save(vec![], vec![moved]).is_err());
        project.path = dir.clone();
        session.workspace = SessionWorkspace::Worktree {
            path: dir.clone(),
            branch: "fake".into(),
        };
        save(vec![project], vec![session.clone()]).unwrap();
        session.id = Uuid::new_v4();
        assert!(save(vec![], vec![session]).is_err());
        let mut state = backend.tasks.task_state.lock();
        assert_eq!(state.projects.len(), 1);
        assert_eq!(state.projects[0].name, "project");
        assert!(!state.projects[0].is_projectless());
        assert_ne!(state.projects[0].created_at, 0);
        assert_eq!(
            state.projects[0].path,
            dir.join("project").canonicalize().unwrap()
        );
        assert!(state.sessions[0].workspace.is_local());
        let mut pending = Project::from_path(dir.join("project/sub"));
        pending.projectless = Some(true);
        state.projects.push(pending);
        drop(state);
        save(vec![], vec![]).unwrap();
        assert_eq!(backend.tasks.task_state.lock().projects.len(), 2);
        drop(backend);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn queue_edits_follow_the_writers_cursor_and_runtime() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        session.begin_turn("question");
        let runtime = Uuid::new_v4();
        session.runtime_event_cursor = Some(crate::model::RuntimeEventCursor {
            runtime_id: runtime,
            epoch: Uuid::new_v4(),
            sequence: 12,
        });
        let observed = QueueVersion::hydrated(&session).unwrap();
        let mut delayed = session.clone();
        session.runtime_event_cursor.as_mut().unwrap().sequence += 1;
        let edit = QueueVersion::for_save(&session, &delayed, Some(runtime)).unwrap();
        assert!(edit.same_turn(observed) && edit.covers(observed));
        delayed.runtime_event_cursor.as_mut().unwrap().sequence -= 1;
        let older = QueueVersion::for_save(&session, &delayed, Some(runtime)).unwrap();
        assert!(!older.covers(observed));
        let replacement = Uuid::new_v4();
        assert!(QueueVersion::for_save(&session, &delayed, Some(replacement)).is_none());
        session.runtime_event_cursor.as_mut().unwrap().runtime_id = replacement;
        assert!(QueueVersion::for_save(&session, &delayed, Some(replacement)).is_none());
        delayed.runtime_event_cursor = None;
        let next = QueueVersion::for_save(&session, &delayed, Some(replacement)).unwrap();
        assert!(!next.same_turn(observed));
    }

    #[test]
    fn partial_queue_observations_protect_missed_ids_and_bound_compact_acks() {
        use crate::model::QueuedMessage;
        let missed = QueuedMessage::new("same text");
        let cancelled = QueuedMessage::new("same text");
        let retained = QueuedMessage::new("kept");
        let appended = QueuedMessage::new("new");
        let mut stored = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        stored.queued_messages = vec![missed.clone(), cancelled.clone(), retained.clone()];
        for authoritative in [false, true] {
            let mut writer = stored.clone();
            writer.queued_messages = vec![appended.clone(), retained.clone(), appended.clone()];
            let sent = queue_ids(&writer).into_iter().collect();
            protect_unobserved_queue(
                &stored,
                &mut writer,
                &[cancelled.id, retained.id],
                authoritative,
            );
            assert_eq!(queue_ids(&writer), [missed.id, retained.id, appended.id]);
            let compact = acknowledged_queue(&writer, &sent);
            assert_eq!(compact, [retained.id, appended.id]);
            let mut empty = writer.clone();
            empty.queued_messages.clear();
            protect_unobserved_queue(&writer, &mut empty, &compact, authoritative);
            assert_eq!(queue_ids(&empty), [missed.id]);
            empty.queued_messages.clear();
            protect_unobserved_queue(&writer, &mut empty, &queue_ids(&writer), authoritative);
            assert!(empty.queued_messages.is_empty());
        }
    }

    #[test]
    fn queued_prompt_is_consumed_once_by_the_authoritative_writer() {
        let item = crate::model::QueuedMessage::new("queued prompt");
        let mut stored = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        stored.queued_messages.push(item.clone());
        let mut legacy = stored.clone();
        legacy.queued_messages.clear();
        let turn_id = legacy.begin_turn(item.content.clone());
        legacy.messages[0].id = item.id;
        protect_unobserved_queue(&stored, &mut legacy, &[], false);
        assert!(legacy.queued_messages.is_empty());
        let mut daemon = legacy;
        protect_unobserved_queue(&stored, &mut daemon, &[], true);
        assert_eq!(queue_ids(&daemon), [item.id]);
        reducer::apply(
            &mut daemon,
            &DriverEvent::PromptSubmitted {
                context: None,
                message: item.content,
                turn_id,
                message_id: item.id,
            },
        )
        .unwrap();
        assert!(daemon.queued_messages.is_empty());
        let mut stale = stored;
        protect_unobserved_queue(&daemon, &mut stale, &[], true);
        assert!(stale.queued_messages.is_empty());
    }

    #[test]
    fn failed_fork_publication_keeps_the_source_and_retries_only_the_database_write() {
        use crate::model::TurnStatus;
        let dir = std::env::temp_dir().join(format!("launcher-publish-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = PersistedState::fresh(dir.clone());
        let source = &mut state.sessions[0];
        let id = source.id;
        source.begin_turn("first");
        source.finish_active_turn(TurnStatus::Completed);
        source.begin_turn("second");
        source.finish_active_turn(TurnStatus::Completed);
        let db = dir.join("app.db");
        StateStore::daemon(db.clone()).save(&mut state).unwrap();
        let backend = LauncherBackend::new(
            DaemonSettingsStore::open(dir.join("settings.json")).unwrap(),
            StateStore::daemon(db.clone()),
        )
        .unwrap();
        let sql = rusqlite::Connection::open(&db).unwrap();
        let fail = "CREATE TRIGGER reject_insert BEFORE INSERT ON session_details
                    BEGIN SELECT RAISE(ABORT, 'disk error'); END;";
        sql.execute_batch(fail).unwrap();
        let source = &state.sessions[0];
        let fork = source
            .fork_through_turn(
                1,
                ProviderResumeCursor::Codex {
                    thread_id: "synthetic".into(),
                },
                "fork",
            )
            .unwrap();
        let fork_op = Operation::new(
            Uuid::new_v4(),
            id,
            &Command::ForkSessionFromResponse {
                turn_count: 1,
                expected_tail_id: None,
            },
        )
        .unwrap();
        backend.tasks.task_store.begin_external(&fork_op).unwrap();
        assert!(backend.publish_fork(source, &fork, &fork_op).is_err());
        assert_eq!(backend.tasks.task_state.lock().sessions.len(), 1);
        sql.execute_batch("DROP TRIGGER reject_insert").unwrap();
        // A failed operation-result write must roll back the already
        // staged message rows and history head.
        sql.execute_batch(
            "CREATE TRIGGER reject_result BEFORE UPDATE OF phase ON operations
            WHEN NEW.phase='completed' BEGIN SELECT RAISE(ABORT, 'disk error'); END;",
        )
        .unwrap();
        assert!(backend.publish_fork(source, &fork, &fork_op).is_err());
        assert_eq!(
            backend
                .tasks
                .task_store
                .session_head(fork.id)
                .unwrap()
                .revision,
            0
        );
        assert_eq!(backend.tasks.task_state.lock().sessions.len(), 1);
        sql.execute_batch("DROP TRIGGER reject_result").unwrap();
        backend.publish_fork(source, &fork, &fork_op).unwrap();
        drop(sql);
        drop(backend);
        let reopened = StateStore::daemon(db);
        let mut restored = reopened.load().unwrap();
        assert_eq!(restored.sessions.len(), 2);
        for session in &mut restored.sessions {
            reopened.hydrate(session).unwrap();
            assert_eq!(session.turns.len(), if session.id == id { 2 } else { 1 });
        }
        assert!(reopened.session_head(fork.id).unwrap().daemon);
        assert!(
            matches!(reopened.replay_operation(&fork_op).unwrap(),Some(ResponsePayload::SessionForked{session}) if session.id == fork.id && session.turns.len()==1)
        );
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn diagnostics_reports_first_delta_once_and_preserves_provider_payloads() {
        let mut timing = ProviderTiming::default();
        let session = Uuid::new_v4();
        let runtime = Uuid::new_v4();
        let turn = Uuid::new_v4();
        let submission = Some((turn, std::time::Instant::now()));
        let mut record = |event| {
            timing.observe(
                &event,
                ProviderKind::Codex,
                session,
                runtime,
                submission,
                false,
            )
        };
        assert!(record(DriverEvent::TurnStarted).is_some());
        let activity = || DriverEvent::Activity {
            id: None,
            kind: ActivityKind::Tool,
            title: "private".into(),
            detail: None,
            complete: false,
        };
        let progress = serde_json::to_value(record(activity()).unwrap()).unwrap();
        assert_eq!(progress["name"], "provider.first_activity");
        assert!(!progress.to_string().contains("private"));
        assert!(record(activity()).is_none());
        assert!(record(DriverEvent::TextDelta(String::new())).is_none());
        let first = record(DriverEvent::ReasoningDelta("private reasoning".into())).unwrap();
        let first = serde_json::to_value(first).unwrap();
        assert_eq!(first["name"], "provider.first_output");
        assert_eq!(first["turn"], turn.to_string());
        assert!(!first.to_string().contains("private reasoning"));
        assert!(record(DriverEvent::TextDelta("abc".into())).is_none());
        assert!(record(DriverEvent::TurnParked).is_some());
        assert!(record(DriverEvent::TurnStarted).is_some());
        assert!(record(DriverEvent::TextDelta("more".into())).is_none());
        let end = record(DriverEvent::TurnFinished {
            success: true,
            summary: None,
        })
        .unwrap();
        assert_eq!(end.output_bytes, Some(24));
        assert_eq!(end.session, Some(session));
        assert_eq!(end.runtime, Some(runtime));
        assert_eq!(end.turn, Some(turn));
    }

    #[test]
    fn diagnostics_separate_cancelled_turns_from_unexpected_exit() {
        let mut timing = ProviderTiming::default();
        let id = Uuid::new_v4();
        let submission = Some((id, std::time::Instant::now()));
        let observe = |timing: &mut ProviderTiming, event, submitted, cancelled| {
            timing
                .observe(&event, ProviderKind::Codex, id, id, submitted, cancelled)
                .unwrap()
        };
        let exit = observe(&mut timing, DriverEvent::ProcessExited, submission, false);
        assert_eq!(exit.cause, Some("turn_interrupted"));
        let idle = observe(&mut timing, DriverEvent::ProcessExited, None, false);
        assert_eq!(idle.cause, None);
        let cancelled = observe(
            &mut timing,
            DriverEvent::TurnFinished {
                success: false,
                summary: Some("private provider summary".into()),
            },
            submission,
            true,
        );
        let record = serde_json::to_value(cancelled).unwrap();
        assert_eq!(record["name"], "provider.turn_cancelled");
        assert!(!record.to_string().contains("private"));
    }

    #[test]
    fn stale_runtime_projection_keeps_newer_transcript_cursor() {
        let runtime_id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let mut existing = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        existing.status = SessionStatus::Working;
        existing.runtime_event_cursor = Some(crate::model::RuntimeEventCursor {
            runtime_id,
            epoch,
            sequence: 10,
        });
        existing.push_message(crate::model::MessageRole::Assistant, "complete so far");

        let mut stale = existing.clone();
        stale.title = "Renamed elsewhere".into();
        stale.messages.clear();
        stale.runtime_event_cursor = Some(crate::model::RuntimeEventCursor {
            runtime_id,
            epoch,
            sequence: 7,
        });

        assert!(session_projection_precedes(
            &existing,
            &stale,
            Some(runtime_id)
        ));
        merge_stale_session_metadata(&mut existing, stale);
        assert_eq!(existing.title, "Renamed elsewhere");
        assert_eq!(existing.messages.len(), 1);
        assert_eq!(existing.runtime_event_cursor.unwrap().sequence, 10);
    }

    #[test]
    fn response_fork_titles_follow_one_numbered_sequence() {
        assert_eq!(
            next_response_fork_title("Fix the bug", ["Fix the bug"]),
            "Fix the bug (2)"
        );
        assert_eq!(
            next_response_fork_title(
                "Fix the bug (2)",
                ["Fix the bug", "Fix the bug (2)", "Fix the bug (4)"]
            ),
            "Fix the bug (5)"
        );
        assert_eq!(
            next_response_fork_title("Plan (2026)", ["Plan (2026)"]),
            "Plan (2026) (2)"
        );
    }

    #[test]
    fn wire_event_round_trip_preserves_ordered_delta_payload() {
        let wire = event_to_wire(DriverEvent::TextDelta("hello".into())).unwrap();
        assert_eq!(wire.kind, "textDelta");
        assert!(matches!(
            event_from_wire(wire).unwrap(),
            DriverEvent::TextDelta(text) if text == "hello"
        ));
    }

    #[test]
    fn wire_event_round_trip_preserves_prompt_submission_identity() {
        let turn_id = Uuid::new_v4();
        let message_id = Uuid::new_v4();
        let wire = event_to_wire(DriverEvent::PromptSubmitted {
            context: None,
            message: "ship it".into(),
            turn_id,
            message_id,
        })
        .unwrap();
        assert_eq!(wire.kind, "promptSubmitted");
        assert_eq!(wire.payload["message"], "ship it");
        assert_eq!(wire.payload["turnId"], turn_id.to_string());
        assert_eq!(wire.payload["messageId"], message_id.to_string());
        assert!(matches!(
            event_from_wire(wire).unwrap(),
            DriverEvent::PromptSubmitted { message, turn_id: decoded_turn, message_id: decoded_message, .. }
                if message == "ship it" && decoded_turn == turn_id && decoded_message == message_id
        ));
    }
}
