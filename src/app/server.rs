//! One desktop connection and its mutable business state. Each context owns
//! its subscriptions, writer and runtime routes. It can be pumped without a
//! GPUI window. Only the view consumes the resulting presentation changes.
use super::*;
use launcher_client::{DaemonClient, DaemonSupervisor, profiles::ServerKey};
mod attachment;
mod catalog;
mod runtime;
mod sync;
mod writes;

pub(super) struct ServerContext {
    key: ServerKey,
    pub(super) daemon: DaemonSupervisor,
    applied_client: DaemonClient,
    pub(super) git: git_scope::GitScope,
    pub(super) directory_terminals: super::terminal_page::DirectoryTerminals,
    sync: sync::ServerSync,
    /// Session details currently being fetched from the daemon. Sidebar rows
    /// stay usable while the selected transcript hydrates asynchronously.
    pub(super) session_hydrations: HashMap<Uuid, Uuid>,
    pub(super) state: PersistedState,
    store: StateStore,
    pub(super) write_generation: u64,
    /// Cached before rendering so path labels can abbreviate the home prefix
    /// without consulting the environment or account database in a frame.
    pub(super) home_directory: Option<PathBuf>,
    /// Drafts are independent of transcript persistence: started tasks key by
    /// session id, while blank New Task pages key by project id.
    pub(super) composer_drafts: ComposerDrafts,
    composer_draft_store: ComposerDraftStore,
    pub(super) composer_draft_save_generation: u64,
    pub(super) probes: Vec<ProviderProbe>,
    pub(super) provider_probe_tx: Sender<(launcher_client::DaemonClient, u64, ProviderProbe)>,
    pub(super) provider_probe_events: Receiver<(launcher_client::DaemonClient, u64, ProviderProbe)>,
    pub(super) provider_actions: HashMap<ProviderKind, ProviderAction>,
    pub(super) provider_update_progress: HashMap<ProviderKind, ProviderUpdateProgress>,
    pub(super) provider_model_discoveries: HashSet<ProviderKind>,
    pub(super) provider_model_discoveries_pending: HashMap<ProviderKind, u64>,
    pub(super) provider_catalog_generation: u64,
    /// CLI version per provider, probed off-thread. Missing key means the
    /// probe has not answered yet; `None` means it ran and found nothing.
    pub(super) provider_versions: HashMap<ProviderKind, Option<String>>,
    pub(super) provider_version_tx: Sender<(
        launcher_client::DaemonClient,
        u64,
        ProviderKind,
        Option<String>,
    )>,
    pub(super) provider_version_events: Receiver<(
        launcher_client::DaemonClient,
        u64,
        ProviderKind,
        Option<String>,
    )>,
    /// Providers with a version probe in flight, so a re-detect cannot stack
    /// a second subprocess on one that has not answered.
    pub(super) provider_version_probes_pending: HashSet<ProviderKind>,
    /// Fast provider detection results from the daemon, including its cached
    /// model catalog. Live discovery revalidates these probes afterward.
    pub(super) provider_detection_tx: Sender<(launcher_client::DaemonClient, u64, ProviderProbe)>,
    pub(super) provider_detection_events:
        Receiver<(launcher_client::DaemonClient, u64, ProviderProbe)>,
    /// Providers the running re-detection has not answered for yet; empty
    /// means no re-detection is in flight.
    pub(super) provider_detection_generation: u64,
    pub(super) provider_detection_remaining: usize,
    /// When provider detection last completed, for the page's "Checked" label.
    pub(super) provider_detection_checked_at: Option<Instant>,
    /// Most recent live-reported slash commands keyed by `(provider, project_id)`
    /// so ACP/Harness commands persist across drafts without bleeding across
    /// unrelated projects, and empty updates clear retracted commands.
    pub(super) provider_reported_commands:
        HashMap<(ProviderKind, Option<Uuid>), Vec<crate::model::ReportedCommand>>,
    /// Sessions that have explicitly received a `DriverEvent::AvailableCommands`
    /// update (including an empty list), distinguishing "retracted to empty"
    /// from "not yet reported".
    pub(super) available_commands_received: HashSet<Uuid>,
    /// Bumped whenever `provider_reported_commands` or session available commands
    /// change, so provider-page caches invalidate cleanly.
    pub(super) provider_reported_commands_generation: u64,
    pub(super) computer_peer: launcher_client::DaemonClient,
    pub(super) computer_permissions: ComputerPermissions,
    pub(super) computer_permission_tx: Sender<(
        launcher_client::DaemonClient,
        Result<ComputerPermissions, String>,
    )>,
    pub(super) computer_permission_events: Receiver<(
        launcher_client::DaemonClient,
        Result<ComputerPermissions, String>,
    )>,
    pub(super) computer_permission_request_pending: bool,
    /// Account quota snapshots shared by settings and the composer.
    pub(super) plan_usage: HashMap<ProviderKind, crate::usage::PlanUsage>,
    /// Why a provider's last fetch failed, kept alongside stale data for the
    /// meter's tooltip. Cleared by that provider's next success.
    pub(super) plan_usage_error: HashMap<ProviderKind, String>,
    pub(super) plan_usage_tx: Sender<(
        Connection,
        ProviderKind,
        Uuid,
        Result<Option<crate::usage::PlanUsage>, String>,
    )>,
    pub(super) plan_usage_events: Receiver<(
        Connection,
        ProviderKind,
        Uuid,
        Result<Option<crate::usage::PlanUsage>, String>,
    )>,
    pub(super) plan_usage_pending: HashMap<ProviderKind, Uuid>,
    /// Fetchable providers with no matching account credential. Unlike a
    /// request failure, this hides the plan section until a later refresh
    /// discovers a newly configured account.
    pub(super) plan_usage_unconfigured: HashSet<ProviderKind>,
    /// When each provider's last fetch settled, successful or not — the
    /// refresh backoff measures from here.
    pub(super) plan_usage_checked_at: HashMap<ProviderKind, std::time::SystemTime>,
    pub(super) plan_usage_received_at: HashMap<ProviderKind, i64>,
    /// Providers whose turn settled since the last fetch, so the meters have
    /// moved.
    pub(super) plan_usage_stale: HashSet<ProviderKind>,
    /// The settings Usage page's snapshot: historical token/cost usage
    /// scanned from provider transcripts off-thread. Frames read only this.
    pub(super) usage_history: Option<crate::usage_history::UsageHistory>,
    /// The window a scan is currently in flight for, so a repeat request for
    /// the same window coalesces while a changed window supersedes it.
    pub(super) usage_history_pending_for: Option<crate::usage_history::UsageWindow>,
    /// Bumped per scan; a result from a superseded scan is discarded.
    pub(super) usage_history_generation: u64,
    /// When the current snapshot landed, for the reopen-staleness check.
    pub(super) usage_history_scanned_at: Option<Instant>,
    /// Goal operations accepted before the session's runtime exists. Goals
    /// attach to the provider thread, not to any turn, so `/goal` on a fresh
    /// task starts the provider and these drain once it installs.
    pub(super) pending_goal_operations: HashMap<Uuid, Vec<crate::model::GoalOperation>>,
    /// A goal or provider restart is starting a runtime without a prompt.
    /// Submissions queue behind it so only one process owns the session.
    pub(super) promptless_runtime_starts: HashSet<Uuid>,
    /// When each session's goal accounting was last reported. The chip adds
    /// the wall clock since then while an active goal's turn runs, so elapsed
    /// pursuit time ticks live the way the Codex CLI shows it.
    pub(super) goal_observed_at: HashMap<Uuid, Instant>,
    /// Cancellable inline path imports, keyed by the stable tag id.
    pub(super) path_uploads: HashMap<String, Arc<std::sync::atomic::AtomicBool>>,
    /// Per-server concurrency limits so a slow remote cannot starve transfers
    /// or file previews on another server.
    pub(super) transfer_slots: Arc<smol::lock::Semaphore>,
    pub(super) preview_slots: Arc<smol::lock::Semaphore>,
    /// Coalesced edge trigger for provider and background result queues. The
    /// payloads stay in their typed channels; this channel only wakes the UI.
    pub(super) event_wake_tx: smol::channel::Sender<()>,
    pub(super) runtimes: HashMap<Uuid, SessionRuntime>,
    pub(super) runtime_attach_pending: HashMap<Uuid, Uuid>,
    pub(super) runtime_attach_misses: HashMap<Uuid, u8>,
    /// Provider-neutral session work which may remain live after a turn ends.
    /// Runtime-only by design: providers reconcile their authoritative state
    /// when the resident transport reconnects.
    pub(super) background_work: HashMap<Uuid, BackgroundWorkRegistry>,
    pub(super) last_background_work_tick: Instant,
    /// Accepted submissions preparing their workspace and provider. Show a
    /// spinner while this non-cancellable background work is in progress.
    pub(super) submission_preparations: HashMap<Uuid, ComposerSubmission>,
    /// Response fork target per source session while its provider-native
    /// branch is being prepared off the UI thread.
    /// A source can have only one in flight because Pi temporarily changes
    /// its resident session while producing a branch.
    pub(super) response_fork_preparations: HashMap<Uuid, usize>,
    /// Start queued follow-ups after the event drain returns the runtime
    /// to the session map so the next turn can reuse it.
    pub(super) pending_queue_drains: Vec<Uuid>,
    pub(super) stream_state_dirty: bool,
    pub(super) last_stream_save: Instant,
    /// Clock for the idle-session sweep, so the check costs one comparison per
    /// frame instead of a scan.
    pub(super) last_idle_session_sweep: Instant,
}

pub(super) struct Startup {
    pub(super) live_sessions: Vec<Uuid>,
    pub(super) wake: smol::channel::Receiver<()>,
    pub(super) errors: smol::channel::Receiver<(Uuid, String)>,
}

/// Never look up a selected host when a read completes. The client handle
/// identifies the exact socket even across reconnects to the same epoch.
#[derive(Clone)]
pub(super) struct Connection {
    pub(super) key: ServerKey,
    pub(super) client: DaemonClient,
}

impl Connection {
    pub(super) fn key(&self) -> ServerKey {
        self.key
    }
}

impl ServerContext {
    pub(super) fn key(&self) -> ServerKey {
        self.key
    }

    /// Reads the last applied catalog without taking the supervisor lock.
    pub(super) fn applied_connection(&self) -> Connection {
        Connection {
            key: self.key,
            client: self.applied_client.clone(),
        }
    }

    pub(super) fn connection(&self) -> Connection {
        Connection {
            key: self.key,
            client: self.daemon.client(),
        }
    }

    pub(super) fn accepts(&self, source: &Connection) -> bool {
        source.key == self.key
            && !source.client.is_disconnected()
            && source.client.same_connection(&self.daemon.client())
    }

    /// Preserve the supervised client's receipt lookup, but bind the write to
    /// exactly the socket whose catalog and Git state are visible. Never move
    /// a confirmed mutation to a replacement socket.
    pub(super) fn workspace_client(
        &self,
    ) -> Option<(Connection, launcher_client::WorkspaceClient)> {
        let source = self.applied_connection();
        let client = launcher_client::WorkspaceClient::supervised(&self.daemon);
        (!source.client.is_disconnected() && source.client.same_connection(client.connection()))
            .then_some((source, client))
    }

    pub(super) fn open(key: ServerKey, daemon: DaemonSupervisor) -> (Self, Startup) {
        let (event_wake_tx, event_wake_events) = smol::channel::bounded(1);
        let mut store = StateStore::remote(daemon.clone());
        store.set_save_wake(event_wake_tx.clone());
        let composer_draft_store = ComposerDraftStore::remote(daemon.clone());
        let (composer_drafts, mut state) = if daemon.is_remote() {
            (ComposerDrafts::default(), PersistedState::empty())
        } else {
            (
                composer_draft_store.load().unwrap_or_else(|error| {
                    launcher_diagnostics::failed("draft.load_failed", &error);
                    ComposerDrafts::default()
                }),
                store.load_or_fresh(),
            )
        };
        let home_directory = store.host_home();
        state.apply_daemon_settings(daemon.settings());
        let mut startup_live_session_ids = state
            .sessions
            .iter()
            .filter(|session| session.status.is_busy())
            .map(|session| session.id)
            .collect::<Vec<_>>();
        if let Some(selected) = state.selected_session
            && state
                .sessions
                .iter()
                .find(|session| session.id == selected)
                .is_some_and(AgentSession::has_started)
            && !startup_live_session_ids.contains(&selected)
        {
            startup_live_session_ids.push(selected);
        }
        for session in &mut state.sessions {
            session.migrate_legacy_state();
            // A provider runtime belongs to the daemon and may still be
            // streaming after this desktop process restarted. Leave its
            // persisted projection intact until the background attachment
            // check proves there is no live runtime to resume.
            if session.status.is_busy() {
                continue;
            }
            if session.status != SessionStatus::Idle {
                session.status = SessionStatus::Idle;
            }
            if let Some(turn) = session
                .turns
                .last_mut()
                .filter(|turn| turn.status == TurnStatus::Running)
            {
                turn.status = TurnStatus::Interrupted;
                turn.completed_at = Some(unix_time());
            }
            for message in &mut session.messages {
                message.streaming = false;
            }
            for block in &mut session.transcript_blocks {
                block.activities.retain(|activity| {
                    activity
                        .reasoning
                        .as_ref()
                        .is_none_or(|reasoning| !reasoning.content.trim().is_empty())
                });
                for activity in &mut block.activities {
                    activity.complete = true;
                }
            }
            session
                .transcript_blocks
                .retain(|block| !block.activities.is_empty());
        }
        let probes = ProviderKind::ALL
            .into_iter()
            .map(|provider| ProviderProbe {
                provider,
                installed: false,
                instance_id: None,
                catalog_source: None,
                path: None,
                models: crate::model_catalog::fallback_models(provider),
                agent_presets: crate::model_catalog::fallback_agent_presets(provider),
            })
            .collect::<Vec<_>>();
        let (provider_probe_tx, provider_probe_events) = unbounded();
        let (provider_version_tx, provider_version_events) = unbounded();
        let (provider_detection_tx, provider_detection_events) = unbounded();
        let (computer_permission_tx, computer_permission_events) = unbounded();
        let (plan_usage_tx, plan_usage_events) = unbounded();

        let startup = Startup {
            live_sessions: startup_live_session_ids,
            wake: event_wake_events,
            errors: daemon.command_errors(),
        };
        let applied_client = daemon.client();
        let sync = sync::ServerSync::start(key, &daemon, event_wake_tx.clone());
        (
            Self {
                key,
                computer_peer: applied_client.clone(),
                git: git_scope::GitScope::default(),
                directory_terminals: super::terminal_page::DirectoryTerminals::new(
                    key,
                    &applied_client,
                ),
                applied_client,
                daemon,
                sync,
                session_hydrations: HashMap::new(),
                state,
                store,
                write_generation: 0,
                home_directory,
                composer_drafts,
                composer_draft_store,
                composer_draft_save_generation: 0,
                probes,
                provider_probe_tx,
                provider_probe_events,
                provider_actions: HashMap::new(),
                provider_update_progress: HashMap::new(),
                provider_model_discoveries: HashSet::new(),
                provider_model_discoveries_pending: HashMap::new(),
                provider_catalog_generation: 0,
                provider_versions: HashMap::new(),
                provider_version_tx,
                provider_version_events,
                provider_version_probes_pending: HashSet::new(),
                provider_detection_tx,
                provider_detection_events,
                provider_detection_generation: 0,
                provider_detection_remaining: 0,
                provider_detection_checked_at: None,
                provider_reported_commands: HashMap::new(),
                available_commands_received: HashSet::new(),
                provider_reported_commands_generation: 0,
                computer_permissions: ComputerPermissions::default(),
                computer_permission_tx,
                computer_permission_events,
                computer_permission_request_pending: false,
                plan_usage: HashMap::new(),
                plan_usage_error: HashMap::new(),
                plan_usage_tx,
                plan_usage_events,
                plan_usage_pending: HashMap::new(),
                plan_usage_unconfigured: HashSet::new(),
                plan_usage_checked_at: HashMap::new(),
                plan_usage_received_at: HashMap::new(),
                plan_usage_stale: HashSet::new(),
                usage_history: None,
                usage_history_pending_for: None,
                usage_history_generation: 0,
                usage_history_scanned_at: None,
                pending_goal_operations: HashMap::new(),
                promptless_runtime_starts: HashSet::new(),
                goal_observed_at: HashMap::new(),
                path_uploads: HashMap::new(),
                transfer_slots: Arc::new(smol::lock::Semaphore::new(4)),
                preview_slots: Arc::new(smol::lock::Semaphore::new(2)),
                event_wake_tx,
                runtimes: HashMap::new(),
                runtime_attach_pending: HashMap::new(),
                runtime_attach_misses: HashMap::new(),
                background_work: HashMap::new(),
                last_background_work_tick: Instant::now(),
                submission_preparations: HashMap::new(),
                response_fork_preparations: HashMap::new(),
                pending_queue_drains: Vec::new(),
                stream_state_dirty: false,
                last_stream_save: Instant::now(),
                last_idle_session_sweep: Instant::now(),
            },
            startup,
        )
    }
}

pub(super) use catalog::CatalogChange;
#[cfg(test)]
pub(super) use catalog::merge_remote_session_catalog;

#[cfg(test)]
mod tests;
