//! Provider backend and driver-event wire translation for `launcher-daemon`.

mod authority;
pub(crate) mod discovery;
mod reducer;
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
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::attachments::AttachmentStore;
use crate::computer_use::{ComputerTarget, ComputerUsePhase, ComputerUseState};
use crate::driver::{self, DriverHandle, DriverStartOptions, SessionOptions};
use crate::model::{
    ActivityKind, AgentSession, Checkpoint, CheckpointStatus, DriverEvent, PermissionOption,
    ProviderKind, ProviderResumeCursor, SessionStatus,
};
use crate::persistence::{
    ComposerDraftChange, ComposerDraftStore, ComposerDraftTarget, PersistedState, StateStore,
};
use crate::settings::DaemonSettingsStore;
use launcher_protocol::provider_session::{ProviderSessionFork, ProviderSessionForkRequest};

/// How many fully hydrated transcripts the daemon keeps resident.
///
/// Hydration is a cache: consumers reload a released session from the store on
/// demand. Without a cap, a daemon that lives for days adopts the transcript
/// of every session its clients have touched — SaveTaskState pushes, hydrate
/// requests, forks, checkpoints — and resident memory grows without bound.
const RESIDENT_TRANSCRIPT_WINDOW: usize = 24;

/// Releases resident transcripts beyond the recency window after a save.
/// `pinned` names sessions with live runtimes; dirty sessions are skipped
/// inside [`PersistedState::trim_idle_transcripts`] because they hold unsaved
/// work.
fn trim_resident_transcripts(state: &mut PersistedState, pinned: &HashSet<Uuid>) {
    state.trim_idle_transcripts(pinned, RESIDENT_TRANSCRIPT_WINDOW);
}

pub struct LauncherBackend {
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
    usage_rates_dir: std::path::PathBuf,
    default_cwd: std::path::PathBuf,
}

impl LauncherBackend {
    pub fn new(settings: DaemonSettingsStore, task_store: StateStore) -> anyhow::Result<Self> {
        let mut task_state = task_store
            .load()
            .context("could not load Launcher task database")?;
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
        let usage_rates_dir = task_store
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
            tasks: Arc::new(Authority::new(task_store, task_state, removed_session_ids)?),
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
            usage_rates_dir,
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

impl Authority {
    /// Capture and persist one ending checkpoint exactly once per daemon.
    /// Desktop and Web may observe the same turn completion concurrently; a
    /// per-turn lock prevents both clients from running the expensive Git
    /// snapshot while leaving unrelated tasks independent.
    fn capture_turn_checkpoint(
        &self,
        cwd: PathBuf,
        session_id: Uuid,
        turn_count: usize,
        events: Option<&EventSink>,
    ) -> anyhow::Result<Checkpoint> {
        let mut timer = crate::checkpoint::CaptureTimer::new(session_id, turn_count);
        let key = (cwd.clone(), session_id, turn_count);
        let capture_lock = {
            let mut locks = self.checkpoint_capture_locks.lock();
            // Completed turns should not retain a path and mutex forever.
            locks.retain(|_, lock| lock.strong_count() > 0);
            locks.get(&key).and_then(Weak::upgrade).unwrap_or_else(|| {
                let lock = Arc::new(Mutex::new(()));
                locks.insert(key, Arc::downgrade(&lock));
                lock
            })
        };
        let _capture = capture_lock.lock();

        let mut turn_id = None;
        {
            let mut state = self.task_state.lock();
            if let Some(index) = state
                .sessions
                .iter()
                .position(|session| session.id == session_id)
            {
                self.task_store.hydrate(&mut state.sessions[index])?;
                let turn = state.sessions[index]
                    .turns
                    .iter()
                    .find(|turn| turn.turn_count == turn_count);
                turn_id = turn.map(|turn| turn.id);
                if let Some(checkpoint) =
                    turn.and_then(|turn| turn.checkpoint.as_ref())
                        .filter(|checkpoint| {
                            matches!(
                                checkpoint.status,
                                CheckpointStatus::Ready | CheckpointStatus::Unavailable
                            )
                        })
                {
                    return Ok(checkpoint.clone());
                }
            }
        }

        timer.stage("lock_and_hydrate", None);
        let pending = turn_id.and_then(|id| {
            self.pending_checkpoints
                .lock()
                .get(&(session_id, id))
                .cloned()
        });
        let checkpoint = match pending {
            Some(checkpoint) => checkpoint,
            None => crate::checkpoint::capture_turn(&cwd, session_id, turn_count)?,
        };
        let mut timer = crate::checkpoint::CaptureTimer::new(session_id, turn_count);
        let mut state = self.task_state.lock();
        if let Some(index) = state
            .sessions
            .iter()
            .position(|session| session.id == session_id)
        {
            self.task_store.hydrate(&mut state.sessions[index])?;
            if let Some(turn_index) = state.sessions[index].turns.iter().position(|turn| {
                turn.turn_count == turn_count && turn_id.is_none_or(|id| turn.id == id)
            }) {
                let key = (session_id, state.sessions[index].turns[turn_index].id);
                if let Err(error) = self.task_store.save_checkpoint(
                    &mut state,
                    index,
                    turn_index,
                    checkpoint.clone(),
                ) {
                    self.pending_checkpoints.lock().insert(key, checkpoint);
                    return Err(error).context("could not persist the captured checkpoint");
                }
                self.pending_checkpoints.lock().remove(&key);
                drop(state);
                if let Some(events) = events {
                    events.checkpoint_published(session_id, key.1);
                }
            }
        }
        timer.stage("persist", Some(checkpoint.files.len()));
        Ok(checkpoint)
    }
}

/// Storage-layout migrations belong to the daemon because both the database
/// rows and the directories name paths on its host. Persist after each move
/// so a later failure cannot leave an earlier project pointing at its old
/// location in SQLite.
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
        match request.command {
            Command::AttachSession => {
                let runtime = self.tasks.sessions.lock().get(&session_id).cloned();
                let Some((runtime_id, driver)) = runtime else {
                    return Ok(ResponsePayload::SessionRuntime {
                        runtime_id: None,
                        supports_steer: false,
                        pending_challenges: None,
                    });
                };
                Ok(ResponsePayload::SessionRuntime {
                    runtime_id: Some(runtime_id),
                    supports_steer: driver.supports_steer(),
                    pending_challenges: Some(self.tasks.pending_challenges(session_id)),
                })
            }
            Command::GetSettings => Ok(ResponsePayload::Settings {
                settings: self.settings.get(),
            }),
            Command::UpdateSettings { settings } => {
                self.settings.replace(settings)?;
                Ok(ResponsePayload::Ack)
            }
            Command::SetLocale { language } => {
                crate::i18n::set_language(crate::i18n::AppLanguage::parse_wire(&language));
                Ok(ResponsePayload::Ack)
            }
            Command::ProbeProvider {
                provider,
                binary_override,
                discover_models,
                probe_version,
            } => {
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
                binary_override,
            } => {
                ensure_shell_environment();
                let mut probe = crate::model::provider_probe(provider, binary_override.as_deref());
                let binary = probe
                    .path
                    .as_deref()
                    .context("Agent client is no longer installed")?;
                crate::provider_maintenance::refresh_catalog_source(provider, binary)?;
                let (models, presets) =
                    crate::model_catalog::discover_live_catalog(provider, binary);
                probe.models = models.context("The client returned no live model list")?;
                probe.agent_presets = presets;
                Ok(ResponsePayload::ProviderProbe {
                    probe,
                    version: None,
                })
            }
            Command::InspectProvider {
                provider,
                project_root,
                binary_override,
            } => {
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
                let (samples, providers_with_data) = self
                    .quota_history
                    .load(provider, &self.settings.get().disabled_providers)?;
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
                Ok(ResponsePayload::ComputerPermissions {
                    permissions: crate::computer_use::probe_permissions(prompt)?,
                })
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
                let rates = crate::usage_history::load_rate_table(&self.usage_rates_dir);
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
                let active_runtimes = self
                    .tasks
                    .sessions
                    .lock()
                    .iter()
                    .map(|(session_id, (runtime_id, _))| (*session_id, *runtime_id))
                    .collect::<HashMap<_, _>>();
                let mut state = self.tasks.task_state.lock();
                let mut merged_projects = state.projects.clone();
                for project in projects {
                    if let Some(existing) = merged_projects.iter_mut().find(|p| p.id == project.id)
                    {
                        *existing = project;
                    } else {
                        merged_projects.push(project);
                    }
                }
                let removed_session_ids = self.tasks.removed_session_ids.lock();
                let mut confirmed_checkpoints = Vec::new();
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
                    let retired = self.tasks.task_store.discard_retired_queue(&mut incoming)?;
                    if compact_ack == Some(true) && incoming.detail_loaded {
                        submitted_queues.insert(
                            incoming.id,
                            incoming.queued_messages.iter().map(|m| m.id).collect(),
                        );
                    }
                    if let Some(existing) = state.sessions.iter_mut().find(|s| s.id == incoming.id)
                    {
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
                            self.tasks.task_store.hydrate(existing)?;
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
                                // A task save can wait behind the ending Git
                                // checkpoint. Wake that same worker if it has
                                // already finished with an empty queue. Never
                                // start an old queue from a new runtime.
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
                                    None if self
                                        .tasks
                                        .pending_checkpoints
                                        .lock()
                                        .keys()
                                        .any(|(id, _)| *id == existing.id) =>
                                    {
                                        incoming = existing.clone()
                                    }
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
                            } else {
                                preserve_daemon_checkpoints(existing, &mut incoming);
                            }
                        }
                    } else if !incoming.detail_loaded {
                        continue;
                    }
                    if incoming.detail_loaded {
                        let pending = self.tasks.pending_checkpoints.lock();
                        if !pending.is_empty() {
                            for turn in &mut incoming.turns {
                                let key = (incoming.id, turn.id);
                                if let Some(checkpoint) = pending.get(&key) {
                                    turn.checkpoint = Some(checkpoint.clone());
                                    confirmed_checkpoints.push(key);
                                }
                            }
                        }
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
                if !confirmed_checkpoints.is_empty() {
                    let mut pending = self.tasks.pending_checkpoints.lock();
                    for key in confirmed_checkpoints {
                        pending.remove(&key);
                    }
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
                let session_cwd = {
                    let mut state = self.tasks.task_state.lock();
                    let session = state.sessions.iter().find(|s| s.id == session_id);
                    let mut hydrated;
                    let cwd = if let Some(session) = session {
                        let session = if session.detail_loaded {
                            session
                        } else {
                            hydrated = session.clone();
                            self.tasks.task_store.hydrate(&mut hydrated)?;
                            &hydrated
                        };
                        session.workspace.path().map(Path::to_owned).or_else(|| {
                            state
                                .projects
                                .iter()
                                .find(|p| p.id == session.project_id)
                                .map(|p| p.path.clone())
                        })
                    } else {
                        None
                    };
                    let projects = state.projects.clone();
                    self.tasks.task_store.update_sessions(
                        &mut state,
                        projects,
                        Vec::new(),
                        Some(session_id),
                    )?;
                    self.tasks.removed_session_ids.lock().insert(session_id);
                    self.tasks
                        .pending_checkpoints
                        .lock()
                        .retain(|(id, _), _| *id != session_id);
                    cwd
                };
                let removed = self.tasks.sessions.lock().remove(&session_id);
                self.tasks.forget(session_id);
                events.remember_queue(session_id, Vec::new(), None);
                drop(removed);
                let _ = self
                    .composer_drafts
                    .apply_changes(vec![ComposerDraftChange {
                        target: ComposerDraftTarget::Session { session_id },
                        draft: None,
                    }]);
                if let Some(cwd) = session_cwd {
                    let _ = crate::workspace::execute(WorkspaceOperation::DeleteSessionRefs {
                        cwd,
                        session_id,
                    });
                }
                let sweep = self.tasks.task_store.blob_sweep();
                let _ = std::thread::Builder::new()
                    .name("launcher-remove-session-sweep".into())
                    .spawn(sweep);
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
                    // Register under the same lock as save_checkpoint, so a
                    // concurrent publish can't pass this snapshot unnoticed.
                    if !request.request_id.is_nil() {
                        events.reading_checkpoint(session);
                    }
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
            Command::SearchSessionMessages { query, limit } => {
                let matches = self.tasks.task_store.session_message_search(query, limit)()?;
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
            Command::SweepBlobs => {
                self.tasks.task_store.blob_sweep()();
                Ok(ResponsePayload::Ack)
            }
            ref cmd @ (Command::ForkSessionFromResponse { .. }
            | Command::RewindSessionToMessage { .. }) => {
                let op = Operation::new(request.request_id, session_id, cmd)?;
                if let Some(prior) = self.tasks.task_store.replay_operation(&op)? {
                    return Ok(prior);
                }
                let result = match cmd {
                    Command::ForkSessionFromResponse {
                        turn_count,
                        expected_tail_id,
                    } => self
                        .fork_session_from_response(session_id, *turn_count, *expected_tail_id, &op)
                        .map(
                            |(session, checkpoint_warning)| ResponsePayload::SessionForked {
                                session,
                                checkpoint_warning,
                            },
                        ),
                    Command::RewindSessionToMessage {
                        turn_count,
                        expected_tail_id,
                    } => self
                        .rewind_session_to_message(session_id, *turn_count, *expected_tail_id, &op)
                        .map(
                            |(session, cleanup_warning)| ResponsePayload::SessionRewound {
                                session,
                                cleanup_warning,
                            },
                        ),
                    _ => unreachable!(),
                };
                // Successful results are committed atomically by
                // publish_session_change. Only post-commit Git cleanup may
                // produce a further warning. Never retry the provider here.
                match &result {
                    Err(_) => self.tasks.task_store.finish_external(&op, None)?,
                    Ok(
                        reply @ ResponsePayload::SessionRewound {
                            cleanup_warning: Some(_),
                            ..
                        },
                    ) => self.tasks.task_store.finish_external(&op, Some(reply))?,
                    _ => {}
                }
                result
            }
            Command::ForkProviderSession { request } => {
                Ok(ResponsePayload::ProviderSessionForked {
                    result: fork_provider_session(request)?,
                })
            }
            Command::Workspace {
                operation:
                    WorkspaceOperation::CaptureTurn {
                        cwd,
                        session_id,
                        turn_count,
                    },
            } => Ok(ResponsePayload::Workspace {
                result: WorkspaceResult::Checkpoint {
                    checkpoint: self.tasks.capture_turn_checkpoint(
                        cwd,
                        session_id,
                        turn_count,
                        Some(&events),
                    )?,
                },
            }),
            Command::Workspace {
                operation:
                    WorkspaceOperation::ReadCheckpoint {
                        session_id,
                        turn_id,
                    },
            } => {
                // A second hydration would also acknowledge newly queued
                // messages that the reconnecting client has never displayed.
                let mut state = self.tasks.task_state.lock();
                let mut result = WorkspaceResult::Ack;
                if let Some(session) = state.sessions.iter_mut().find(|s| s.id == session_id) {
                    let resident = session.detail_loaded;
                    self.tasks.task_store.hydrate(session)?;
                    if let Some(checkpoint) = session
                        .turns
                        .iter()
                        .rev()
                        .find(|turn| turn.id == turn_id)
                        .and_then(|turn| turn.checkpoint.clone())
                    {
                        result = WorkspaceResult::Checkpoint { checkpoint };
                    }
                    if !resident {
                        session.release_transcript();
                    }
                }
                Ok(ResponsePayload::Workspace { result })
            }
            Command::Workspace { operation } => {
                if let WorkspaceOperation::CaptureTurnStart {
                    session_id,
                    turn_count,
                    ..
                } = &operation
                {
                    // A reconnect can enqueue a capture while the offline
                    // worker is starting the same turn. Once accepted, its
                    // pre-prompt snapshot must never include provider edits.
                    // A client may have saved a provisional turn before Prompt.
                    let mut state = self.tasks.task_state.lock();
                    if let Some(session) = state.sessions.iter_mut().find(|s| s.id == *session_id) {
                        let resident = session.detail_loaded;
                        self.tasks.task_store.hydrate(session)?;
                        let turn = session
                            .turns
                            .iter()
                            .rev()
                            .find(|t| t.turn_count == *turn_count)
                            .map(|t| (t.id, t.provider_turn_started));
                        if !resident {
                            session.release_transcript();
                        }
                        if let Some((id, started)) = turn
                            && (started
                                || self.tasks.task_store.prompt_recorded(*session_id, id)?)
                        {
                            bail!("cannot replace the starting checkpoint of an accepted turn");
                        }
                    }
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
            Command::Start { options } => {
                let provider = decode_enum(&options.provider)?;
                let options = DriverStartOptions {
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
                self.tasks.settle_stalled(session_id, None)?;
                let previous_id = self
                    .tasks
                    .sessions
                    .lock()
                    .get(&session_id)
                    .map(|(id, _)| *id);
                if let Some(previous_id) = previous_id {
                    if previous_id == runtime_id {
                        bail!("runtime is already running; attach to it instead");
                    }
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
                let queue_changed = self.tasks.seed(session_id, provider, &options);
                let handle = driver::start_local(provider, options, event_sender)
                    .inspect_err(|_| self.tasks.forget(session_id))?;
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
                    .inspect_err(|_| self.tasks.forget(session_id))?;
                self.tasks
                    .sessions
                    .lock()
                    .insert(session_id, (runtime_id, handle));
                start.commit();
                Ok(ResponsePayload::Started { supports_steer })
            }
            ref command @ Command::Prompt { .. } => {
                self.tasks
                    .submit(session_id, runtime_id, request.request_id, command, &events)
            }
            Command::Cancel
            | Command::Respond { .. }
            | Command::RespondUserInput { .. }
            | Command::Rollback { .. }
            | Command::Fork { .. } => {
                let (response, reveal) = self.tasks.control(
                    session_id,
                    runtime_id,
                    request.request_id,
                    request.command,
                )?;
                if let Some(event) = reveal {
                    // Commit a fresh cursor so a subsequent reattachment
                    // cannot replay an already answered request as live.
                    self.tasks.commit_batch(
                        session_id,
                        &events,
                        &[event_from_wire(event)?],
                        None,
                    )?;
                }
                Ok(response)
            }
            Command::CloseSession => {
                self.tasks.settle_stalled(session_id, Some(runtime_id))?;
                if self
                    .tasks
                    .sessions
                    .lock()
                    .get(&session_id)
                    .is_some_and(|(rid, _)| *rid == runtime_id)
                {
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
                handle_driver_command(&driver, command)
            }
        }
    }
}

impl Backend for LauncherBackend {
    fn manages_runtime_start(&self) -> bool {
        true
    }

    fn handle(&self, request: Request, events: EventSink) -> anyhow::Result<ResponsePayload> {
        self.discovery.run(request, |request| {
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
        existing.project_id = incoming.project_id;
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
            || existing.project_id != incoming.project_id
            || existing.workspace != incoming.workspace
            || existing.model != incoming.model
            || existing.runtime_mode != incoming.runtime_mode
            || existing.reasoning_effort != incoming.reasoning_effort
            || existing.service_tier != incoming.service_tier
            || existing.context_window != incoming.context_window)
    {
        let saved = changed.get_or_insert_with(|| existing.clone());
        saved.title = incoming.title;
        saved.project_id = incoming.project_id;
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
    queue.retain(|q| !existing.messages.iter().any(|m| m.id == q.id));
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
        existing.project_id = incoming.project_id;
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

/// Ending checkpoints are produced and stored by the daemon. A second client
/// may still save a projection created just before capture completed; never
/// let that stale projection erase the canonical Git snapshot.
fn preserve_daemon_checkpoints(existing: &AgentSession, incoming: &mut AgentSession) {
    for turn in &mut incoming.turns {
        let Some(checkpoint) = existing
            .turns
            .iter()
            .find(|candidate| candidate.turn_count == turn.turn_count)
            .and_then(|candidate| candidate.checkpoint.as_ref())
            .filter(|checkpoint| {
                matches!(
                    checkpoint.status,
                    CheckpointStatus::Ready | CheckpointStatus::Unavailable
                )
            })
        else {
            continue;
        };
        turn.checkpoint = Some(checkpoint.clone());
    }
}

impl LauncherBackend {
    /// Fork a response using only daemon-host state.
    ///
    /// A browser must never reconstruct or persist this operation itself:
    /// provider-native sessions, checkpoint refs, and the task database all
    /// belong to the daemon and may be on another machine.
    fn fork_session_from_response(
        &self,
        session_id: Uuid,
        turn_count: usize,
        expected_tail_id: Option<Uuid>,
        operation: &Operation,
    ) -> anyhow::Result<(AgentSession, Option<String>)> {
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
        self.tasks.task_store.begin_external(operation, None)?;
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

        let fork_id = forked.id;
        for turn in &mut forked.turns {
            if let Some(checkpoint) = turn.checkpoint.as_mut() {
                checkpoint.git_ref =
                    crate::checkpoint::checkpoint_ref(fork_id, checkpoint.turn_count);
            }
        }
        let checkpoint_warning =
            crate::checkpoint::copy_session_refs(&cwd, source.id, fork_id, turn_count)
                .err()
                .map(|error| error.to_string());

        // Provider state can already exist. Retain its copied refs on a
        // failed commit and do not replay the provider fork automatically.
        self.publish_session_change(&source, &mut forked, operation, checkpoint_warning.as_deref()).with_context(|| format!(
            "could not persist fork {fork_id}; check the provider fork and retained Git refs before trying again"
        ))?;
        Ok((forked, checkpoint_warning))
    }

    fn publish_session_change(
        &self,
        source: &AgentSession,
        changed: &mut AgentSession,
        operation: &Operation,
        checkpoint_warning: Option<&str>,
    ) -> anyhow::Result<()> {
        let pinned = self.tasks.sessions.lock().keys().copied().collect();
        let mut state = self.tasks.task_state.lock();
        let current = state
            .sessions
            .iter_mut()
            .find(|s| s.id == source.id)
            .context("the source task was removed during the operation")?;
        if changed.id == source.id {
            self.tasks.task_store.hydrate(current)?;
            // Provider operations run without the catalog lock. A second
            // client may have submitted a new turn or edited the queue.
            if current.updated_at != source.updated_at
                || current.status != source.status
                || current.runtime_event_cursor != source.runtime_event_cursor
                || current.provider_cursor != source.provider_cursor
                || current.title != source.title
                || current
                    .turns
                    .iter()
                    .map(|t| t.id)
                    .ne(source.turns.iter().map(|t| t.id))
                || current
                    .queued_messages
                    .iter()
                    .map(|m| m.id)
                    .ne(source.queued_messages.iter().map(|m| m.id))
            {
                bail!("the source task changed while it was being rewound");
            }
            preserve_daemon_checkpoints(current, changed);
        }
        let projects = state.projects.clone();
        let warning = serde_json::to_string(&checkpoint_warning)?;
        self.tasks.task_store.update_with_change(
            &mut state,
            projects,
            vec![changed.clone()],
            None,
            Some(&crate::persistence::journal::Change {
                session_id: changed.id,
                expected: None,
                payload: &warning,
                kind: if changed.id == source.id {
                    "rewind"
                } else {
                    "fork"
                },
                operation: Some(operation),
                terminal: false,
            }),
        )?;
        trim_resident_transcripts(&mut state, &pinned);
        Ok(())
    }

    /// Restore the daemon-host worktree, provider conversation, and stored
    /// transcript to immediately before one user turn.
    fn rewind_session_to_message(
        &self,
        session_id: Uuid,
        turn_count: usize,
        expected_tail_id: Option<Uuid>,
        operation: &Operation,
    ) -> anyhow::Result<(AgentSession, Option<String>)> {
        let (source, cwd) = {
            let mut state = self.tasks.task_state.lock();
            let source_index = state
                .sessions
                .iter()
                .position(|session| session.id == session_id)
                .ok_or_else(|| anyhow!("the task is unavailable"))?;
            self.tasks
                .task_store
                .hydrate(&mut state.sessions[source_index])
                .context("could not load the task")?;
            let source = state.sessions[source_index].clone();
            let project = state
                .projects
                .iter()
                .find(|project| project.id == source.project_id)
                .ok_or_else(|| anyhow!("the task project is unavailable"))?;
            let cwd = source.workspace.path().unwrap_or(&project.path).to_owned();
            (source, cwd)
        };
        validate_history_tail(&source, expected_tail_id)?;
        validate_message_rewind(&source, turn_count)?;

        // Resolve the executable before touching the worktree. Even native
        // transcript operations are immediately followed by a replacement
        // prompt, so accepting a rewind that cannot resume would strand the
        // user at a provider state the UI cannot continue.
        let binary = self.provider_binary(source.provider)?;
        let retained_turn_count = turn_count.saturating_sub(1);
        let rollback_turns = source.provider_turns_after(retained_turn_count);
        let provider_turn_count = source
            .turns
            .iter()
            .take(retained_turn_count)
            .filter(|turn| turn.provider_turn_started)
            .count();
        let provider_resume_at = retained_turn_count
            .checked_sub(1)
            .and_then(|index| source.turns.get(index))
            .and_then(|turn| turn.provider_resume_at.clone());

        // Keep other clients from staging, checking out, or committing while
        // rewind replaces the index and working tree. Hold the permit through
        // publication and any restoration of the safety snapshot.
        let root = crate::repo_sync::root(&cwd)?;
        let _write = crate::repo_sync::Checkout::open(&root)?.begin_write()?;
        let turn_start_ref = crate::checkpoint::turn_start_ref(session_id, turn_count);
        let retained_ref = crate::checkpoint::checkpoint_ref(session_id, retained_turn_count);
        let restore_ref = if crate::checkpoint::try_has_ref(&cwd, &turn_start_ref)? {
            turn_start_ref
        } else {
            retained_ref
        };
        if !crate::checkpoint::try_has_ref(&cwd, &restore_ref)? {
            bail!("the checkpoint before this message is unavailable");
        }

        let safety_ref = format!(
            "refs/launcher/revert-backup-{session_id}-{}",
            Uuid::new_v4()
        );
        self.tasks
            .task_store
            .begin_external(operation, Some(&safety_ref))?;
        crate::checkpoint::capture_ref(&cwd, &safety_ref)
            .context("could not create a rewind safety snapshot")?;
        if let Err(error) = crate::checkpoint::restore_ref(&cwd, &restore_ref) {
            return Err(restore_rewind_safety(
                &cwd,
                &safety_ref,
                "could not restore the selected checkpoint",
                error,
            ));
        }

        let provider_rewind = self.rewind_provider_response(
            &source,
            &cwd,
            &binary,
            retained_turn_count,
            rollback_turns,
            provider_turn_count,
            provider_resume_at,
        );
        let (provider_cursor, message_ids, reset_native_session) = match provider_rewind {
            Ok(result) => result,
            Err(error) => {
                return Err(restore_rewind_safety(
                    &cwd,
                    &safety_ref,
                    "the provider rejected the rewind",
                    error,
                ));
            }
        };

        // Every provider resumes from the newly stored cursor on the next
        // prompt. Dropping a resident source driver also prevents its late
        // events from racing the rewound transcript.
        let removed = self.tasks.sessions.lock().remove(&session_id);
        self.tasks.forget(session_id);
        drop(removed);

        let mut rewound = source.clone();
        if !message_ids.is_empty() {
            for turn in rewound.turns.iter_mut().take(retained_turn_count) {
                if let Some(remapped) = turn
                    .provider_resume_at
                    .as_ref()
                    .and_then(|message_id| message_ids.get(message_id))
                    .cloned()
                {
                    turn.provider_resume_at = Some(remapped);
                }
            }
        }
        if reset_native_session {
            rewound.provider_cursor = None;
        } else if let Some(cursor) = provider_cursor {
            rewound.provider_cursor = Some(cursor);
        }
        rewound.truncate_after_turn(retained_turn_count);
        rewound.status = SessionStatus::Idle;
        self.publish_rewind(&source, rewound, &cwd, &safety_ref, operation)
    }

    fn publish_rewind(
        &self,
        source: &AgentSession,
        mut rewound: AgentSession,
        cwd: &Path,
        safety_ref: &str,
        operation: &Operation,
    ) -> anyhow::Result<(AgentSession, Option<String>)> {
        // The provider and working tree have changed already. A failed
        // database commit must preserve both the previous projection and
        // every ref needed for reconciliation. Never repeat provider rollback.
        self.publish_session_change(source, &mut rewound, operation, None).with_context(|| format!(
            "could not persist rewind; check provider and worktree before retrying, safety snapshot retained at {safety_ref}"
        ))?;
        let cleanup_warning = crate::checkpoint::delete_turn_refs_after(
            cwd,
            source.id,
            rewound.turns.len(),
            source.turns.len(),
        )
        .and_then(|()| crate::checkpoint::delete_ref(cwd, safety_ref))
        .err()
        .map(|error| format!("{error}; safety snapshot retained at {safety_ref}"));
        Ok((rewound, cleanup_warning))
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

    #[allow(clippy::too_many_arguments)]
    fn rewind_provider_response(
        &self,
        source: &AgentSession,
        cwd: &Path,
        binary: &Path,
        retained_turn_count: usize,
        rollback_turns: usize,
        provider_turn_count: usize,
        provider_resume_at: Option<String>,
    ) -> anyhow::Result<(Option<ProviderResumeCursor>, HashMap<String, String>, bool)> {
        if rollback_turns == 0 {
            return Ok((None, HashMap::new(), false));
        }
        let reset_native_session = retained_turn_count == 0
            && matches!(
                source.provider,
                ProviderKind::Antigravity
                    | ProviderKind::Claude
                    | ProviderKind::Cursor
                    | ProviderKind::Grok
            );
        if reset_native_session {
            return Ok((None, HashMap::new(), true));
        }

        match source.provider {
            ProviderKind::Claude => {
                let Some(ProviderResumeCursor::Claude { session_id, .. }) =
                    source.provider_cursor.as_ref()
                else {
                    bail!("Claude's native session is unavailable");
                };
                let fork = fork_provider_session(ProviderSessionForkRequest::Claude {
                    session_id: session_id.clone(),
                    resume_at: provider_resume_at,
                    turn_count: provider_turn_count,
                    title: format!("{} (rewind)", source.display_title()),
                })?;
                Ok((Some(fork.cursor), fork.message_ids, false))
            }
            ProviderKind::OpenCode => {
                let cursor = if let Some(driver) = self.history_driver(source.id) {
                    driver
                        .rollback(rollback_turns)?
                        .ok_or_else(|| anyhow!("OpenCode returned no rewound-session cursor"))?
                } else {
                    let Some(ProviderResumeCursor::OpenCode { session_id, .. }) =
                        source.provider_cursor.as_ref()
                    else {
                        bail!("OpenCode's native session is unavailable");
                    };
                    fork_provider_session(ProviderSessionForkRequest::OpenCode {
                        binary: binary.to_owned(),
                        session_id: session_id.clone(),
                        turn_count: provider_turn_count,
                    })?
                    .cursor
                };
                Ok((Some(cursor), HashMap::new(), false))
            }
            ProviderKind::Amp => {
                let Some(ProviderResumeCursor::Amp {
                    thread_id,
                    fork_context,
                }) = source.provider_cursor.as_ref()
                else {
                    bail!("Amp's native thread is unavailable");
                };
                let cursor = fork_provider_session(ProviderSessionForkRequest::Amp {
                    binary: binary.to_owned(),
                    cwd: cwd.to_owned(),
                    thread_id: thread_id.clone(),
                    fork_context: fork_context.clone(),
                    turn_count: provider_turn_count,
                })?
                .cursor;
                Ok((Some(cursor), HashMap::new(), false))
            }
            ProviderKind::Antigravity => {
                let cursor = fork_provider_session(ProviderSessionForkRequest::Antigravity {
                    source: source.clone(),
                    turn_count: retained_turn_count,
                })?
                .cursor;
                Ok((Some(cursor), HashMap::new(), false))
            }
            ProviderKind::Cursor => {
                let cursor = fork_provider_session(ProviderSessionForkRequest::Cursor {
                    source: source.clone(),
                    turn_count: retained_turn_count,
                })?
                .cursor;
                Ok((Some(cursor), HashMap::new(), false))
            }
            ProviderKind::Grok => {
                let Some(ProviderResumeCursor::Grok { session_id }) =
                    source.provider_cursor.as_ref()
                else {
                    bail!("Grok Build's native session is unavailable");
                };
                let cursor = fork_provider_session(ProviderSessionForkRequest::Grok {
                    binary: binary.to_owned(),
                    cwd: cwd.to_owned(),
                    session_id: session_id.clone(),
                    turn_count: provider_turn_count,
                })?
                .cursor;
                Ok((Some(cursor), HashMap::new(), false))
            }
            ProviderKind::Codex
            | ProviderKind::DeepSeek
            | ProviderKind::OhMyPi
            | ProviderKind::Pi => Ok((
                self.rollback_response_with_driver(source, cwd, binary, rollback_turns)?,
                HashMap::new(),
                false,
            )),
            // Unreachable through the UI, which hides rewinding for providers
            // that answer `supports_conversation_rollback` with false.
            ProviderKind::Fx | ProviderKind::Kimi => {
                bail!(
                    "{} cannot rewind a conversation to a turn",
                    source.provider.display_name()
                )
            }
        }
    }

    fn rollback_response_with_driver(
        &self,
        source: &AgentSession,
        cwd: &Path,
        binary: &Path,
        rollback_turns: usize,
    ) -> anyhow::Result<Option<ProviderResumeCursor>> {
        if let Some(driver) = self.history_driver(source.id) {
            return driver.rollback(rollback_turns);
        }

        let event_sender = driver::detached_events();
        let driver = driver::start_local(
            source.provider,
            DriverStartOptions {
                binary: binary.to_owned(),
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
        driver.rollback(rollback_turns)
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

fn validate_message_rewind(source: &AgentSession, turn_count: usize) -> anyhow::Result<()> {
    if !matches!(source.status, SessionStatus::Idle | SessionStatus::Failed) {
        bail!("stop the task before editing a prior message");
    }
    let Some(turn) = source
        .turns
        .iter()
        .find(|turn| turn.turn_count == turn_count)
    else {
        bail!("the selected message is unavailable");
    };
    if !source.messages.iter().any(|message| {
        message.turn_id == Some(turn.id) && message.role == crate::model::MessageRole::User
    }) {
        bail!("the selected user message is unavailable");
    }
    let rollback_turns = source.provider_turns_after(turn_count.saturating_sub(1));
    if rollback_turns > 0 && source.provider_cursor.is_none() {
        bail!("the provider conversation is unavailable");
    }
    Ok(())
}

fn restore_rewind_safety(
    cwd: &Path,
    safety_ref: &str,
    context: &str,
    error: anyhow::Error,
) -> anyhow::Error {
    match crate::checkpoint::restore_ref(cwd, safety_ref) {
        Ok(()) => anyhow!(
            "{context}: {error}; the original worktree was restored, safety snapshot retained at {safety_ref}"
        ),
        Err(restore_error) => anyhow!(
            "{context}: {error}; restoring the safety snapshot also failed: {restore_error}; snapshot: {safety_ref}"
        ),
    }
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
        Command::Steer { prompt } => driver.steer(prompt),
        Command::Cancel => driver.cancel(),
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
        Command::ApplyOptions { options } => {
            return Ok(ResponsePayload::OptionsApplied {
                applied: driver.apply_options(SessionOptions {
                    mode: decode_enum(&options.mode)?,
                    model: options.model,
                    reasoning_effort: options.reasoning_effort,
                    service_tier: options.service_tier,
                    context_window: options.context_window,
                }),
            });
        }
        Command::Rollback { turns } => {
            let cursor = driver
                .rollback(turns)?
                .map(serde_json::to_value)
                .transpose()?;
            return Ok(ResponsePayload::Cursor { cursor });
        }
        Command::Fork { turns_to_remove } => {
            let cursor = Some(serde_json::to_value(driver.fork(turns_to_remove)?)?);
            return Ok(ResponsePayload::Cursor { cursor });
        }
        Command::AttachSession
        | Command::Start { .. }
        | Command::GetSettings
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
        | Command::SearchSessionMessages { .. }
        | Command::ListProviderSessions { .. }
        | Command::LoadProviderSession { .. }
        | Command::LoadComposerDrafts
        | Command::SaveComposerDrafts { .. }
        | Command::ApplyComposerDraftChanges { .. }
        | Command::CompareComposerDraftChanges { .. }
        | Command::StoreBlob { .. }
        | Command::ImportAttachment { .. }
        | Command::ImportPathAttachment { .. }
        | Command::ReadBlob { .. }
        | Command::ReadAttachment { .. }
        | Command::SweepBlobs
        | Command::ForkSessionFromResponse { .. }
        | Command::RewindSessionToMessage { .. }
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

fn decode_enum<T: DeserializeOwned>(value: &str) -> anyhow::Result<T> {
    serde_json::from_value(Value::String(value.to_owned()))
        .with_context(|| format!("invalid protocol enum value {value:?}"))
}

pub fn encode_enum<T: Serialize>(value: T) -> anyhow::Result<String> {
    serde_json::to_value(value)?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("protocol enum did not serialize as a string"))
}

/// Observes lifecycle boundaries on the forwarding thread. Text, reasoning
/// and tool payloads never cross into diagnostics. Only the first delta
/// of each provider turn produces a timing record.
#[derive(Default)]
struct ProviderTiming {
    started: Option<std::time::Instant>,
    awaiting_output: bool,
    awaiting_activity: bool,
    output_bytes: u64,
}

impl ProviderTiming {
    fn observe(
        &mut self,
        event: &DriverEvent,
        provider: crate::model::ProviderKind,
        session: Uuid,
        runtime: Uuid,
    ) -> Option<launcher_diagnostics::Event> {
        let mut elapsed = None;
        let mut cause = None;
        let name = match event {
            DriverEvent::Connected { .. } => "provider.connected",
            // A parked provider can wake and announce the same turn again.
            DriverEvent::TurnStarted if self.started.is_some() => "provider.turn_continued",
            DriverEvent::TurnStarted => {
                self.started = Some(std::time::Instant::now());
                self.awaiting_output = true;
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
                elapsed = self.started.take().map(|t| t.elapsed());
                if *success {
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
            DriverEvent::ProcessExited => "provider.process_exited",
            _ => return None,
        };
        let total_bytes =
            matches!(event, DriverEvent::TurnFinished { .. }).then_some(self.output_bytes);
        let source = match event {
            DriverEvent::ReasoningDelta(_) => Some("reasoning"),
            DriverEvent::TextDelta(_) => Some("text"),
            _ => None,
        };
        let mut event = launcher_diagnostics::Event::scoped(name, session, runtime);
        event.output_bytes = total_bytes;
        event.source = source;
        event.provider = Some(provider.id());
        if let Some(message) = cause {
            event.describe(message);
        }
        event.elapsed_ms = elapsed.map(|duration| duration.as_millis() as u64);
        Some(event)
    }
}

fn event_to_wire(event: DriverEvent) -> anyhow::Result<WireDriverEvent> {
    let (kind, payload) = match event {
        DriverEvent::RuntimeEventCursorAdvanced(_) => {
            bail!("client-only runtime cursors cannot be sent by the daemon")
        }
        DriverEvent::Connected { provider_cursor } => {
            ("connected", serde_json::to_value(provider_cursor)?)
        }
        DriverEvent::AgentPresetSelected(preset) => {
            ("agentPresetSelected", serde_json::to_value(preset)?)
        }
        DriverEvent::AutoTitleUpdated(title) => ("autoTitleUpdated", serde_json::to_value(title)?),
        DriverEvent::AvailableCommands(commands) => {
            ("availableCommands", serde_json::to_value(commands)?)
        }
        DriverEvent::TurnStarted => ("turnStarted", Value::Null),
        DriverEvent::TurnParked => ("turnParked", Value::Null),
        DriverEvent::TextDelta(text) => ("textDelta", Value::String(text)),
        DriverEvent::ReasoningDelta(text) => ("reasoningDelta", Value::String(text)),
        DriverEvent::Activity {
            id,
            kind,
            title,
            detail,
            complete,
        } => (
            "activity",
            json!({
                "id": id,
                "kind": kind,
                "title": title,
                "detail": detail,
                "complete": complete,
            }),
        ),
        DriverEvent::RichActivity(activity) => ("richActivity", serde_json::to_value(activity)?),
        DriverEvent::BackgroundWork(work) => ("backgroundWork", serde_json::to_value(work)?),
        DriverEvent::Permission {
            request_id,
            title,
            detail,
            options,
        } => (
            "permission",
            json!({
                "requestId": request_id,
                "title": title,
                "detail": detail,
                "options": options,
            }),
        ),
        DriverEvent::UserInputRequested {
            request_id,
            questions,
        } => (
            "userInputRequested",
            json!({
                "requestId": request_id,
                "questions": questions,
            }),
        ),
        DriverEvent::ComputerUseUpdated(state) => (
            "computerUseUpdated",
            serde_json::to_value(ComputerUseWire {
                target: state.target,
                phase: state.phase,
                visible: state.visible,
                image_url: state.image_url,
            })?,
        ),
        DriverEvent::PromptSubmitted {
            message,
            turn_id,
            message_id,
        } => (
            "promptSubmitted",
            json!({ "message": message, "turnId": turn_id, "messageId": message_id }),
        ),
        DriverEvent::SteerAccepted { message } => ("steerAccepted", json!({ "message": message })),
        DriverEvent::SteerRejected { message, reason } => (
            "steerRejected",
            json!({ "message": message, "reason": reason }),
        ),
        DriverEvent::UsageUpdated {
            context_tokens,
            context_window,
        } => (
            "usageUpdated",
            json!({
                "contextTokens": context_tokens,
                "contextWindow": context_window,
            }),
        ),
        DriverEvent::PlanUsageUpdated(usage) => ("planUsageUpdated", serde_json::to_value(usage)?),
        DriverEvent::GoalUpdated(goal) => ("goalUpdated", serde_json::to_value(goal)?),
        DriverEvent::TurnFinished { success, summary } => (
            "turnFinished",
            json!({ "success": success, "summary": summary }),
        ),
        DriverEvent::Error(error) => ("error", Value::String(error)),
        DriverEvent::ProcessExited => ("processExited", Value::Null),
    };
    Ok(WireDriverEvent::new(kind, payload))
}

pub fn event_from_wire(event: WireDriverEvent) -> anyhow::Result<DriverEvent> {
    let payload = event.payload;
    Ok(match event.kind.as_str() {
        "connected" => DriverEvent::Connected {
            provider_cursor: serde_json::from_value(payload)?,
        },
        "agentPresetSelected" => DriverEvent::AgentPresetSelected(serde_json::from_value(payload)?),
        "autoTitleUpdated" => DriverEvent::AutoTitleUpdated(serde_json::from_value(payload)?),
        "availableCommands" => DriverEvent::AvailableCommands(serde_json::from_value(payload)?),
        "turnStarted" => DriverEvent::TurnStarted,
        "turnParked" => DriverEvent::TurnParked,
        "textDelta" => DriverEvent::TextDelta(serde_json::from_value(payload)?),
        "reasoningDelta" => DriverEvent::ReasoningDelta(serde_json::from_value(payload)?),
        "activity" => {
            let activity: ActivityWire = serde_json::from_value(payload)?;
            DriverEvent::Activity {
                id: activity.id,
                kind: activity.kind,
                title: activity.title,
                detail: activity.detail,
                complete: activity.complete,
            }
        }
        "richActivity" => DriverEvent::RichActivity(serde_json::from_value(payload)?),
        "backgroundWork" => DriverEvent::BackgroundWork(serde_json::from_value(payload)?),
        "permission" => {
            let permission: PermissionWire = serde_json::from_value(payload)?;
            DriverEvent::Permission {
                request_id: permission.request_id,
                title: permission.title,
                detail: permission.detail,
                options: permission.options,
            }
        }
        "userInputRequested" => {
            let request: UserInputWire = serde_json::from_value(payload)?;
            DriverEvent::UserInputRequested {
                request_id: request.request_id,
                questions: request.questions,
            }
        }
        "computerUseUpdated" => {
            let state: ComputerUseWire = serde_json::from_value(payload)?;
            DriverEvent::ComputerUseUpdated(ComputerUseState {
                target: state.target,
                phase: state.phase,
                visible: state.visible,
                image_url: state.image_url,
            })
        }
        "promptSubmitted" => {
            let submitted: SubmittedPromptWire = serde_json::from_value(payload)?;
            DriverEvent::PromptSubmitted {
                message: submitted.message,
                turn_id: submitted.turn_id,
                message_id: submitted.message_id,
            }
        }
        "steerAccepted" => {
            let steer: AcceptedSteerWire = serde_json::from_value(payload)?;
            DriverEvent::SteerAccepted {
                message: steer.message,
            }
        }
        "steerRejected" => {
            let steer: RejectedSteerWire = serde_json::from_value(payload)?;
            DriverEvent::SteerRejected {
                message: steer.message,
                reason: steer.reason,
            }
        }
        "usageUpdated" => {
            let usage: UsageWire = serde_json::from_value(payload)?;
            DriverEvent::UsageUpdated {
                context_tokens: usage.context_tokens,
                context_window: usage.context_window,
            }
        }
        "planUsageUpdated" => DriverEvent::PlanUsageUpdated(serde_json::from_value(payload)?),
        "goalUpdated" => DriverEvent::GoalUpdated(serde_json::from_value(payload)?),
        "turnFinished" => {
            let finished: TurnFinishedWire = serde_json::from_value(payload)?;
            DriverEvent::TurnFinished {
                success: finished.success,
                summary: finished.summary,
            }
        }
        "error" => DriverEvent::Error(serde_json::from_value(payload)?),
        "processExited" => DriverEvent::ProcessExited,
        kind => bail!("daemon sent an unsupported driver event {kind:?}"),
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubmittedPromptWire {
    message: String,
    turn_id: Uuid,
    message_id: Uuid,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivityWire {
    id: Option<String>,
    kind: ActivityKind,
    title: String,
    detail: Option<String>,
    complete: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PermissionWire {
    request_id: String,
    title: String,
    detail: String,
    options: Vec<PermissionOption>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserInputWire {
    request_id: String,
    questions: Vec<crate::model::UserInputQuestion>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ComputerUseWire {
    target: Option<ComputerTarget>,
    phase: ComputerUsePhase,
    visible: bool,
    image_url: Option<String>,
}

#[derive(Deserialize)]
struct AcceptedSteerWire {
    message: String,
}

#[derive(Deserialize)]
struct RejectedSteerWire {
    message: String,
    reason: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageWire {
    context_tokens: Option<u64>,
    context_window: Option<u64>,
}

#[derive(Deserialize)]
struct TurnFinishedWire {
    success: bool,
    summary: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn failed_publication_retains_checkpoint_and_rewind_safety_until_commit() {
        use crate::checkpoint::{capture_ref, checkpoint_ref, has_ref};
        use crate::model::TurnStatus;
        let dir = std::env::temp_dir().join(format!("launcher-publish-{}", Uuid::new_v4()));
        let cwd = dir.join("synthetic-repo");
        std::fs::create_dir_all(&cwd).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&cwd)
                .status()
                .unwrap()
                .success()
        );
        let file = cwd.join("file");
        std::fs::write(&file, "original").unwrap();
        let mut state = PersistedState::fresh(cwd.clone());
        let source = &mut state.sessions[0];
        let id = source.id;
        source.begin_turn("first");
        source.finish_active_turn(TurnStatus::Completed);
        source.begin_turn("second");
        source.finish_active_turn(TurnStatus::Completed);
        let turn_id = source.turns[1].id;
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
        assert!(
            backend
                .tasks
                .capture_turn_checkpoint(cwd.clone(), id, 2, None)
                .is_err()
        );
        assert!(
            backend.tasks.task_state.lock().sessions[0].turns[1]
                .checkpoint
                .is_none()
        );
        let pending = backend.tasks.pending_checkpoints.lock()[&(id, turn_id)].clone();
        assert!(has_ref(&cwd, &pending.git_ref));
        std::fs::write(&file, "later work").unwrap();
        sql.execute_batch("DROP TRIGGER reject_insert").unwrap();
        let checkpoint = backend
            .tasks
            .capture_turn_checkpoint(cwd.clone(), id, 2, None)
            .unwrap();
        assert_eq!(checkpoint, pending);
        let saved = std::process::Command::new("git")
            .current_dir(&cwd)
            .args(["show", &format!("{}:file", checkpoint.git_ref)])
            .output()
            .unwrap();
        assert_eq!(saved.stdout, b"original");

        let source = backend.tasks.task_state.lock().sessions[0].clone();
        let mut fork = source
            .fork_through_turn(
                1,
                ProviderResumeCursor::Codex {
                    thread_id: "synthetic".into(),
                },
                "fork",
            )
            .unwrap();
        let safety = "refs/launcher/revert-backup-test";
        capture_ref(&cwd, safety).unwrap();
        let mut rewound = source.clone();
        rewound.truncate_after_turn(1);
        let fork_op = Operation::new(
            Uuid::new_v4(),
            id,
            &Command::ForkSessionFromResponse {
                turn_count: 1,
                expected_tail_id: None,
            },
        )
        .unwrap();
        let rewind_op = Operation::new(
            Uuid::new_v4(),
            id,
            &Command::RewindSessionToMessage {
                turn_count: 2,
                expected_tail_id: None,
            },
        )
        .unwrap();
        backend
            .tasks
            .task_store
            .begin_external(&fork_op, None)
            .unwrap();
        backend
            .tasks
            .task_store
            .begin_external(&rewind_op, Some(safety))
            .unwrap();
        sql.execute_batch(fail).unwrap();
        assert!(
            backend
                .publish_session_change(&source, &mut fork, &fork_op, None)
                .is_err()
        );
        assert_eq!(backend.tasks.task_state.lock().sessions.len(), 1);
        let error = backend
            .publish_rewind(&source, rewound.clone(), &cwd, safety, &rewind_op)
            .unwrap_err();
        assert!(error.to_string().contains(safety));
        assert!(has_ref(&cwd, safety));
        assert!(has_ref(&cwd, &checkpoint_ref(id, 2)));
        assert_eq!(backend.tasks.task_state.lock().sessions[0].turns.len(), 2);
        sql.execute_batch("DROP TRIGGER reject_insert").unwrap();
        // A failed operation-result write must roll back the already
        // staged message rows and history head, and preserve the safety ref.
        sql.execute_batch(
            "CREATE TRIGGER reject_result BEFORE UPDATE OF phase ON operations
            WHEN NEW.phase='completed' BEGIN SELECT RAISE(ABORT, 'disk error'); END;",
        )
        .unwrap();
        let before = backend.tasks.task_store.session_head(id).unwrap().revision;
        assert!(
            backend
                .publish_rewind(&source, rewound.clone(), &cwd, safety, &rewind_op)
                .is_err()
        );
        assert!(has_ref(&cwd, safety));
        assert!(has_ref(&cwd, &checkpoint_ref(id, 2)));
        assert_eq!(
            backend.tasks.task_store.session_head(id).unwrap().revision,
            before
        );
        assert_eq!(backend.tasks.task_state.lock().sessions[0].turns.len(), 2);
        sql.execute_batch("DROP TRIGGER reject_result").unwrap();
        // Retry only the database publication, never the provider or worktree.
        let (_, warning) = backend
            .publish_rewind(&source, rewound, &cwd, safety, &rewind_op)
            .unwrap();
        assert!(warning.is_none());
        assert!(!has_ref(&cwd, safety));
        assert!(!has_ref(&cwd, &checkpoint_ref(id, 2)));
        drop(sql);
        drop(backend);
        let reopened = StateStore::daemon(db);
        let mut restored = reopened.load().unwrap();
        reopened.hydrate(&mut restored.sessions[0]).unwrap();
        assert_eq!(restored.sessions.len(), 1);
        assert_eq!(restored.sessions[0].turns.len(), 1);
        assert!(reopened.session_head(id).unwrap().daemon);
        assert!(
            matches!(reopened.replay_operation(&rewind_op).unwrap(),Some(ResponsePayload::SessionRewound{session,..}) if session.turns.len()==1)
        );
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn diagnostics_reports_first_delta_once_and_preserves_provider_payloads() {
        let mut timing = ProviderTiming::default();
        let session = Uuid::new_v4();
        let runtime = Uuid::new_v4();
        let mut record =
            |event| timing.observe(&event, crate::model::ProviderKind::Codex, session, runtime);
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
    fn client_projection_cannot_replace_a_daemon_checkpoint() {
        let mut existing = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        existing.begin_turn("change it");
        existing.finish_active_turn(crate::model::TurnStatus::Completed);
        let checkpoint = Checkpoint {
            turn_count: 1,
            git_ref: "refs/launcher/canonical".into(),
            status: CheckpointStatus::Ready,
            files: Vec::new(),
            additions: 0,
            deletions: 0,
            created_at: 1,
        };
        existing.turns[0].checkpoint = Some(checkpoint.clone());

        let mut incoming = existing.clone();
        incoming.turns[0].checkpoint = Some(Checkpoint {
            git_ref: "refs/launcher/stale-client".into(),
            ..checkpoint.clone()
        });
        preserve_daemon_checkpoints(&existing, &mut incoming);

        assert_eq!(incoming.turns[0].checkpoint.as_ref(), Some(&checkpoint));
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
    fn message_rewind_requires_a_settled_user_turn_and_provider_cursor() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        session.begin_turn("change it");
        session.mark_active_turn_provider_started();
        session.provider_cursor = Some(ProviderResumeCursor::Codex {
            thread_id: "thread".into(),
        });
        session.finish_active_turn(crate::model::TurnStatus::Completed);

        assert!(validate_history_tail(&session, None).is_ok());
        assert!(validate_history_tail(&session, Some(session.turns[0].id)).is_ok());
        assert!(validate_history_tail(&session, Some(Uuid::new_v4())).is_err());
        assert!(validate_message_rewind(&session, 1).is_ok());

        let mut busy = session.clone();
        busy.status = SessionStatus::Working;
        assert!(validate_message_rewind(&busy, 1).is_err());

        let mut missing_cursor = session.clone();
        missing_cursor.provider_cursor = None;
        assert!(validate_message_rewind(&missing_cursor, 1).is_err());

        let mut missing_message = session;
        missing_message.messages.clear();
        assert!(validate_message_rewind(&missing_message, 1).is_err());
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
            DriverEvent::PromptSubmitted { message, turn_id: decoded_turn, message_id: decoded_message }
                if message == "ship it" && decoded_turn == turn_id && decoded_message == message_id
        ));
    }
}
