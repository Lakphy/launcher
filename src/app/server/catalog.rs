//! Merge one host's catalog and reconcile controls before releasing replay.
use super::*;

struct RuntimeSnapshot {
    runtime_id: Uuid,
    // Older daemons omit the field. An explicit empty list clears controls.
    challenges: Option<Vec<DriverEvent>>,
}

pub(super) struct RemoteTaskStateSnapshot {
    home_directory: Option<PathBuf>,
    resync: HashSet<Uuid>,
    runtimes: HashMap<Uuid, RuntimeSnapshot>,
    pub(super) drafts: Option<ComposerDrafts>,
    started: Instant,
    reconnected: bool,
    projects: Vec<Project>,
    sessions: Vec<AgentSession>,
}

impl RemoteTaskStateSnapshot {
    pub(super) fn needs_ordered_delivery(&self) -> bool {
        self.reconnected || !self.resync.is_empty()
    }
}

pub(in crate::app) struct CatalogChange {
    pub(in crate::app) reconnected: Option<DaemonClient>,
    pub(in crate::app) initial: bool,
    pub(in crate::app) removed: Vec<Uuid>,
    pub(in crate::app) selected_refreshed: bool,
    pub(in crate::app) clear_input: bool,
}

// Replay handles events newer than the snapshot. Restore only controls that
// would otherwise be skipped, without advancing the transcript cursor.
pub(super) fn restored_challenges(
    session: &mut AgentSession,
    runtime_id: Uuid,
    pending: Option<Vec<launcher_client::SequencedEvent>>,
) -> Vec<DriverEvent> {
    if session.active_turn_id().is_none() {
        return vec![];
    }
    let Some(cursor) = session.runtime_event_cursor else {
        return vec![];
    };
    // Respond and AttachSession are serialized. Hydration can run ahead
    // of both on another worker. Only a matching runtime with an explicit
    // empty set can confirm that the waiting snapshot is already obsolete.
    if cursor.runtime_id == runtime_id
        && session.status == SessionStatus::Waiting
        && pending.as_ref().is_some_and(Vec::is_empty)
    {
        session.status = SessionStatus::Working;
    }
    // Only the latest control of each kind is visible. The daemon presents
    // the previous one again when the user answers the current request.
    let mut permission = false;
    let mut input = false;
    let mut controls: Vec<_> = pending
        .into_iter()
        .flatten()
        .rev()
        .filter(|frame| {
            frame.session_id == session.id
                && frame.runtime_id == runtime_id
                && frame.runtime_id == cursor.runtime_id
                && frame.epoch == cursor.epoch
                && frame.sequence <= cursor.sequence
                && match frame.event.kind.as_str() {
                    "permission" => !std::mem::replace(&mut permission, true),
                    "userInputRequested" => !std::mem::replace(&mut input, true),
                    _ => false,
                }
        })
        .filter_map(|frame| launcher_client::event_from_wire(frame.event).ok())
        .collect();
    controls.reverse();
    controls
}

// Replace controls synchronously with their snapshot. Putting a historical
// request back on the event queue would let it outlive a newer snapshot.
// Return whether the selected session's input editor needs to be cleared.
fn reconcile_challenges(
    permission: &mut Option<PendingPermission>,
    input: &mut Option<PendingUserInput>,
    controls: Vec<DriverEvent>,
) -> bool {
    *permission = None;
    let previous = input.take();
    for control in controls {
        match control {
            DriverEvent::Permission {
                request_id,
                title,
                detail,
                options,
            } => {
                *permission = Some(PendingPermission {
                    request_id,
                    title,
                    detail,
                    options,
                });
            }
            DriverEvent::UserInputRequested {
                request_id,
                questions,
            } if !questions.is_empty() => {
                *input = Some(PendingUserInput::new(request_id, questions));
            }
            _ => {}
        }
    }
    if previous.as_ref().map(|p| &p.request_id) == input.as_ref().map(|p| &p.request_id) {
        *input = previous;
        false
    } else {
        true
    }
}

pub(super) fn load_remote_task_state(
    client: &launcher_client::DaemonClient,
    reconnected: bool,
) -> anyhow::Result<RemoteTaskStateSnapshot> {
    let started = Instant::now();
    let response = client.request(
        Uuid::nil(),
        Uuid::nil(),
        launcher_client::Command::LoadTaskState,
    )?;
    let launcher_client::ResponsePayload::TaskState {
        projects,
        mut sessions,
        projectless_root,
        home_directory,
        ..
    } = response
    else {
        anyhow::bail!("launcher-daemon returned an invalid task-state response");
    };
    let mut projects = projects;
    launcher_client::projectless::classify_legacy(&mut projects, projectless_root.as_deref());
    let resync = client.take_resync_sessions();
    let mut runtimes = HashMap::new();
    for session in &mut sessions {
        session.detail_loaded = false;
        if resync.contains(&session.id) {
            let fetched = client.request(
                Uuid::nil(),
                Uuid::nil(),
                launcher_client::Command::HydrateSession {
                    session_id: session.id,
                },
            );
            match fetched {
                Ok(launcher_client::ResponsePayload::Session {
                    session: Some(mut full),
                }) => {
                    // A replay gap also affects runtimes already installed on
                    // this client. Recover controls before releasing live events.
                    if full.active_turn_id().is_some() {
                        match client.request(
                            session.id,
                            Uuid::nil(),
                            launcher_client::Command::AttachSession,
                        ) {
                            Ok(launcher_client::ResponsePayload::SessionRuntime {
                                runtime_id: Some(runtime_id),
                                pending_challenges,
                                ..
                            }) => {
                                let challenges = pending_challenges.map(|pending| {
                                    restored_challenges(&mut full, runtime_id, Some(pending))
                                });
                                runtimes.insert(
                                    session.id,
                                    RuntimeSnapshot {
                                        runtime_id,
                                        challenges,
                                    },
                                );
                            }
                            Err(_) => continue, // leave unhydrated for retry_snapshots
                            _ => {}
                        }
                    }
                    full.detail_loaded = true;
                    *session = full;
                }
                _ => {}
            }
        }
    }
    Ok(RemoteTaskStateSnapshot {
        home_directory,
        resync,
        runtimes,
        drafts: None,
        started,
        reconnected,
        projects,
        sessions,
    })
}

/// Replace only the affected list entries. A removed session has no local
/// entry, so a stale catalog cannot recreate it while the delete is in flight.
fn protect_local_catalog(
    state: &PersistedState,
    snapshot: &mut RemoteTaskStateSnapshot,
    protected: &HashSet<Uuid>,
) {
    snapshot
        .sessions
        .retain(|session| !protected.contains(&session.id));
    let mut missing_projects = HashSet::new();
    for session in &state.sessions {
        if protected.contains(&session.id) {
            if session.has_started() {
                snapshot.sessions.push(session.list_projection());
            }
            missing_projects.insert(session.project_id);
        } else if !session.has_started() {
            missing_projects.insert(session.project_id);
        }
    }
    for project in &snapshot.projects {
        missing_projects.remove(&project.id);
    }
    snapshot.projects.extend(
        state
            .projects
            .iter()
            .filter(|p| missing_projects.contains(&p.id))
            .cloned(),
    );
}

/// Merge the daemon's list-only session projection into the desktop catalog.
///
/// Existing rows may already contain a hydrated transcript, so only list
/// metadata is copied from the projection. A locally attached runtime remains
/// authoritative for transient status and timestamps until its own events are
/// drained.
pub(in crate::app) fn merge_remote_session_catalog(
    local: &mut Vec<AgentSession>,
    remote: Vec<AgentSession>,
    has_local_runtime: impl Fn(Uuid) -> bool,
) -> Vec<Uuid> {
    let remote_ids = remote
        .iter()
        .map(|session| session.id)
        .collect::<HashSet<_>>();
    let removed = local
        .iter()
        .filter(|session| session.has_started() && !remote_ids.contains(&session.id))
        .map(|session| session.id)
        .collect::<Vec<_>>();
    local.retain(|session| !session.has_started() || remote_ids.contains(&session.id));

    let mut positions = local
        .iter()
        .enumerate()
        .map(|(index, session)| (session.id, index))
        .collect::<HashMap<_, _>>();
    for remote in remote {
        if let Some(&index) = positions.get(&remote.id) {
            let local = &mut local[index];
            local.title = remote.title;
            local.auto_title = remote.auto_title;
            local.project_id = remote.project_id;
            local.provider = remote.provider;
            local.model = remote.model;
            local.created_at = remote.created_at;
            local.last_reply_at = remote.last_reply_at;
            if !has_local_runtime(local.id) {
                local.status = remote.status;
                local.updated_at = remote.updated_at;
            }
        } else {
            positions.insert(remote.id, local.len());
            local.push(remote);
        }
    }

    removed
}

impl ServerContext {
    /// The only consumer of the subscription. A stale socket can neither
    /// retire a runtime nor unlock a pending snapshot on its replacement.
    pub(in crate::app) fn next_catalog(&mut self) -> Option<CatalogChange> {
        loop {
            let (source, result) = self.sync.next_catalog()?;
            if !self.accepts(&source) {
                continue;
            }
            match result {
                Ok(snapshot) => return Some(self.merge_catalog(source.client, snapshot)),
                Err(error) => {
                    let mut event = launcher_diagnostics::Event::new("state.sync_failed");
                    event.classify_only(&error);
                    event.error();
                }
            }
        }
    }

    fn merge_catalog(
        &mut self,
        client: DaemonClient,
        mut snapshot: RemoteTaskStateSnapshot,
    ) -> CatalogChange {
        let reconnected = if self.applied_client.same_connection(&client) {
            None
        } else {
            self.git = git_scope::GitScope::default();
            self.directory_terminals.reconnect(&client);
            self.applied_client = client.clone();
            self.runtime_attach_misses.clear();
            self.provider_versions.clear();
            self.computer_peer = client.clone();
            self.computer_permissions = ComputerPermissions::default();
            self.computer_permission_request_pending = false;
            self.usage_history = None;
            self.usage_history_pending_for = None;
            self.usage_history_scanned_at = None;
            self.usage_history_generation = self.usage_history_generation.wrapping_add(1);
            self.plan_usage.clear();
            self.plan_usage_error.clear();
            self.plan_usage_pending.clear();
            self.plan_usage_unconfigured.clear();
            self.plan_usage_checked_at.clear();
            self.plan_usage_received_at.clear();
            self.plan_usage_stale.clear();
            Some(client.clone())
        };
        let mut clear_input = false;
        self.home_directory = snapshot.home_directory.take();
        let initial = self.daemon.is_remote() && self.state.sessions.is_empty();
        if initial
            && self.composer_draft_save_generation == 0
            && let Some(mut drafts) = snapshot.drafts.take()
            && self.composer_draft_store.adopt_initial_drafts(&drafts)
        {
            drafts.strip_pending_paths();
            self.composer_drafts = drafts;
        }
        let mut protected =
            self.store
                .protect_catalog(&self.state, snapshot.started, snapshot.reconnected);
        // A reply may have been enqueued after AttachSession read its
        // controls. Don't resurrect that request, even when another request
        // is still open and the session status didn't change.
        protected.extend(
            snapshot
                .resync
                .iter()
                .filter(|id| {
                    self.runtimes
                        .get(id)
                        .is_some_and(|r| r.controls_changed_at >= snapshot.started)
                })
                .copied(),
        );
        // Another device can answer a question while we're disconnected.
        // The final answer has no replay frame, so a contiguous replay alone
        // cannot retire the old control. Only re-read tasks still showing one.
        let mut recheck = HashSet::new();
        if snapshot.reconnected {
            for (&id, runtime) in &self.runtimes {
                if (runtime.pending_permission.is_some() || runtime.pending_user_input.is_some())
                    && !snapshot.resync.contains(&id)
                {
                    recheck.insert(id);
                }
            }
        }
        // Hold new live events until this projection is installed. If an
        // earlier local save is still pending, retake the snapshot after ACK.
        let release = if !snapshot.resync.is_empty() || !recheck.is_empty() {
            let mut retry = HashSet::new();
            let mut ready = Vec::new();
            for id in &snapshot.resync {
                let row = snapshot.sessions.iter().find(|s| s.id == *id);
                if protected.contains(id) || row.is_some_and(|s| !s.detail_loaded) {
                    retry.insert(*id);
                } else {
                    ready.push((*id, row.and_then(|s| s.runtime_event_cursor)));
                }
            }
            Some(async move {
                for (id, cursor) in ready {
                    client.finish_snapshot(id, cursor);
                }
                if !recheck.is_empty() {
                    client.retry_snapshots(recheck);
                }
                if !retry.is_empty() {
                    smol::Timer::after(Duration::from_secs(1)).await;
                    client.retry_snapshots(retry);
                }
            })
        } else {
            None
        };
        // The daemon excludes the writer from catalog notifications. A read
        // already in flight can still predate a local creation, edit or delete.
        protect_local_catalog(&self.state, &mut snapshot, &protected);
        // A gap requires a full snapshot. Never roll back an already newer
        // local projection or a session with an unacknowledged save.
        let mut selected_refreshed = false;
        for full in snapshot
            .sessions
            .iter()
            .filter(|s| s.detail_loaded && !protected.contains(&s.id))
        {
            if let Some(local) = self.state.sessions.iter_mut().find(|s| s.id == full.id) {
                if let (Some(old), Some(new)) =
                    (local.runtime_event_cursor, full.runtime_event_cursor)
                    && old.epoch == new.epoch
                    && old.runtime_id == new.runtime_id
                    && old.sequence > new.sequence
                {
                    continue;
                }
                *local = full.clone();
                selected_refreshed |= self.state.selected_session == Some(full.id);
                let attached = snapshot.runtimes.remove(&full.id);
                if let Some(runtime) = self.runtimes.get_mut(&full.id) {
                    if attached
                        .as_ref()
                        .is_some_and(|a| a.runtime_id != runtime.runtime_id)
                    {
                        // Only detach this route. The replacement process
                        // belongs to the server and is attached below.
                        self.runtimes.remove(&full.id);
                        continue;
                    }
                    // A replay gap can skip the transition from a tool to
                    // streaming text. Continue the hydrated row on this
                    // already-attached route just as on a fresh attachment.
                    runtime.stream_phase = restored_stream_phase(full);
                    let controls = if full.active_turn_id().is_none() {
                        Some(Vec::new())
                    } else {
                        attached.and_then(|a| a.challenges)
                    };
                    if let Some(controls) = controls
                        && reconcile_challenges(
                            &mut runtime.pending_permission,
                            &mut runtime.pending_user_input,
                            controls,
                        )
                        && self.state.selected_session == Some(full.id)
                    {
                        clear_input = true;
                    }
                }
            }
        }

        let removed =
            merge_remote_session_catalog(&mut self.state.sessions, snapshot.sessions, |id| {
                self.runtimes.contains_key(&id) || self.promptless_runtime_starts.contains(&id)
            });
        for session_id in &removed {
            self.runtime_attach_pending.remove(session_id);
            self.runtime_attach_misses.remove(session_id);
            self.runtimes.remove(session_id);
            self.background_work.remove(session_id);
            self.session_hydrations.remove(session_id);
            self.goal_observed_at.remove(session_id);
            self.pending_goal_operations.remove(session_id);
            self.available_commands_received.remove(session_id);
        }
        self.state.projects = snapshot.projects;
        if let Some(release) = release {
            smol::spawn(release).detach();
        }
        CatalogChange {
            reconnected,
            initial,
            removed,
            selected_refreshed,
            clear_input,
        }
    }
}

#[cfg(test)]
mod save_catalog_tests {
    use super::*;

    #[test]
    fn attachment_recovers_covered_approvals_without_replaying_text_or_newer_events() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        session.begin_turn("request");
        let runtime_id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        session.runtime_event_cursor = Some(crate::model::RuntimeEventCursor {
            runtime_id,
            epoch,
            sequence: 5,
        });
        let approval = launcher_client::SequencedEvent {
            session_id: session.id,
            runtime_id,
            epoch,
            sequence: 4,
            event: launcher_client::WireDriverEvent::new(
                "permission",
                serde_json::json!({
                    "requestId": "pending", "title": "Allow?", "detail": "test", "options": []
                }),
            ),
        };
        let mut text = approval.clone();
        text.event = launcher_client::WireDriverEvent::new("textDelta", "already saved".into());
        let mut newer = approval.clone();
        newer.sequence = 6;
        let mut old = approval.clone();
        old.epoch = Uuid::new_v4();
        let controls = restored_challenges(
            &mut session,
            runtime_id,
            Some(vec![text, old, approval.clone(), newer]),
        );
        assert!(
            matches!(controls.as_slice(), [DriverEvent::Permission { request_id, .. }] if request_id == "pending")
        );
        assert_eq!(session.runtime_event_cursor.unwrap().sequence, 5);
        session.status = SessionStatus::Waiting;
        restored_challenges(&mut session, runtime_id, None);
        assert_eq!(session.status, SessionStatus::Waiting);
        restored_challenges(&mut session, Uuid::new_v4(), Some(vec![]));
        assert_eq!(session.status, SessionStatus::Waiting);
        restored_challenges(&mut session, runtime_id, Some(vec![]));
        assert_eq!(session.status, SessionStatus::Working);
        session.finish_active_turn(TurnStatus::Completed);
        assert!(restored_challenges(&mut session, runtime_id, Some(vec![approval])).is_empty());
    }

    #[test]
    fn repeated_snapshots_preserve_typed_answers_only_for_the_same_pending_request() {
        let mut permission = None;
        let mut input = None;
        let question = |id: &str| DriverEvent::UserInputRequested {
            request_id: id.into(),
            questions: vec![UserInputQuestion {
                id: "q".into(),
                header: "Which one?".into(),
                question: "Choose a file".into(),
                options: vec![],
                multi_select: false,
            }],
        };
        assert!(reconcile_challenges(
            &mut permission,
            &mut input,
            vec![question("a")]
        ));
        input
            .as_mut()
            .unwrap()
            .custom_answers
            .insert("q".into(), "draft".into());
        assert!(!reconcile_challenges(
            &mut permission,
            &mut input,
            vec![question("a")]
        ));
        assert_eq!(input.as_ref().unwrap().custom_answers["q"], "draft");
        assert!(reconcile_challenges(
            &mut permission,
            &mut input,
            vec![question("b")]
        ));
        assert!(input.as_ref().unwrap().custom_answers.is_empty());
        assert!(reconcile_challenges(&mut permission, &mut input, vec![]));
        assert!(input.is_none());
    }

    #[test]
    fn catalog_keeps_new_and_modified_tasks_and_hides_pending_removals() {
        let mut state = PersistedState::fresh(PathBuf::from("/synthetic/project"));
        let project = state.projects[0].id;
        state.sessions[0].begin_turn("existing");
        let existing = state.sessions[0].id;
        let mut old = state.sessions[0].list_projection();
        old.title = "old".into();
        state.session_mut(existing).unwrap().title = "pending edit".into();
        let mut started = state.new_session(project, ProviderKind::Codex);
        started.begin_turn("unconfirmed creation");
        let created = started.id;
        state.push_session(started);
        let deleted = state
            .new_session(project, ProviderKind::Codex)
            .list_projection();
        let remote = state
            .new_session(project, ProviderKind::Codex)
            .list_projection();
        let remote_id = remote.id;
        let protected = HashSet::from([existing, created, deleted.id]);
        let mut snapshot = RemoteTaskStateSnapshot {
            home_directory: None,
            resync: HashSet::new(),
            runtimes: HashMap::new(),
            drafts: None,
            started: Instant::now(),
            reconnected: true,
            projects: Vec::new(),
            sessions: vec![old, deleted, remote],
        };
        protect_local_catalog(&state, &mut snapshot, &protected);
        assert_eq!(snapshot.projects[0].id, project);
        assert!(
            merge_remote_session_catalog(&mut state.sessions, snapshot.sessions, |_| false)
                .is_empty()
        );
        assert_eq!(state.sessions.len(), 3);
        assert_eq!(state.sessions[0].title, "pending edit");
        assert_eq!(state.sessions[1].id, created);
        assert_eq!(
            state.sessions[1].messages[0].content,
            "unconfirmed creation"
        );
        assert_eq!(state.sessions[2].id, remote_id);
    }
}
