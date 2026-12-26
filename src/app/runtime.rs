use super::*;
use launcher_diagnostics::Event as Diagnostic;

fn start_driver(mut request: DriverStartRequest, cwd: PathBuf) -> anyhow::Result<PreparedDriver> {
    request.options.cwd = cwd;
    let (event_tx, events) = driver::event_channel(request.event_wake);
    let (runtime_id, handle) = driver::start_remote(
        request.daemon,
        request.session_id,
        request.project_id,
        request.expected_runtime_id,
        request.provider,
        request.options,
        event_tx,
    )?;
    Ok(PreparedDriver {
        runtime_id,
        handle,
        events,
    })
}

impl PreparedDriver {
    /// A managed start may have attached to another writer's provider.
    /// Only legacy starts own the process and should close it on discard.
    fn discard(self) {
        if !self.handle.daemon_runtime() {
            self.handle.close();
        }
    }
}

fn attach_driver(
    daemon: launcher_client::DaemonSupervisor,
    session_id: Uuid,
    event_wake: smol::channel::Sender<()>,
) -> anyhow::Result<Option<(AgentSession, PreparedDriver)>> {
    let Some(mut session) = launcher_client::persistence::hydrate_session(&daemon, session_id)?
    else {
        return Ok(None);
    };
    let client = daemon.client();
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

// Replay handles events newer than the snapshot. Restore only controls that
// would otherwise be skipped, without advancing the transcript cursor.
fn restored_challenges(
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

fn load_remote_task_state(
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
        source: Some(client.clone()),
        drafts: None,
        started,
        reconnected,
        projects,
        sessions,
    })
}

/// The running turn and the user message that opened it — the identity other
/// clients adopt when the daemon publishes this submission to the runtime.
pub(super) fn submitted_prompt_identity(session: &AgentSession) -> (Option<Uuid>, Option<Uuid>) {
    let Some(turn_id) = session.active_turn_id() else {
        return (None, None);
    };
    let message_id = session
        .messages
        .iter()
        .find(|message| message.turn_id == Some(turn_id) && message.role == MessageRole::User)
        .map(|message| message.id);
    (Some(turn_id), message_id)
}

/// Only the exact optimistic user row can be returned to the editor. A
/// delayed error must never unwind a provider-started or replacement turn.
fn rejected_submission(
    session: &mut AgentSession,
    turn_id: Uuid,
    message_id: Uuid,
) -> Option<ComposerSubmission> {
    if session.active_turn_id() != Some(turn_id)
        || session.turns.last()?.provider_turn_started
        || session
            .queued_messages
            .iter()
            .any(|entry| entry.id == message_id)
    {
        return None;
    }
    let row = session.messages.iter().find(|row| {
        row.id == message_id && row.turn_id == Some(turn_id) && row.role == MessageRole::User
    })?;
    let submission = ComposerSubmission {
        queued_message_id: None,
        prompt: row.content.clone(),
        display_content: row.display_content.clone(),
        attachments: row.attachments.clone(),
    };
    session.unwind_unstarted_turn(turn_id);
    session.status = SessionStatus::Idle;
    Some(submission)
}

pub(super) fn session_has_active_provider_turn(session: &AgentSession) -> bool {
    session.is_busy()
        && session
            .turns
            .last()
            .is_some_and(|turn| turn.status == TurnStatus::Running && turn.provider_turn_started)
}

/// None means that restarting would interrupt work. An empty batch means
/// the CLI was probed but there is no resident session to replace.
fn provider_restart_targets(
    sessions: &[AgentSession],
    provider: ProviderKind,
    attached: impl Fn(Uuid) -> bool,
    in_use: impl Fn(Uuid) -> bool,
) -> Option<Vec<&AgentSession>> {
    let mut targets = Vec::new();
    for session in sessions.iter().filter(|s| s.provider == provider) {
        if session.is_busy() || session.active_turn_id().is_some() || in_use(session.id) {
            return None;
        }
        if attached(session.id) {
            targets.push(session);
        }
    }
    Some(targets)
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
pub(super) fn merge_remote_session_catalog(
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

/// Perform every blocking operation between accepting a submission and
/// starting its provider. This function is called only from the background
/// executor; the UI thread owns applying the returned workspace afterward.
fn prepare_submission(
    workspace_client: launcher_client::WorkspaceClient,
    project: Project,
    plan: branches::SubmissionWorkspace,
    driver_start: Option<anyhow::Result<DriverStartRequest>>,
    session_id: Uuid,
    prompt: &str,
) -> anyhow::Result<PreparedSubmission> {
    let workspace = plan.resolve(|| {
        Ok(branches::inspect_checkout(&workspace_client, project.path.clone())?.is_some())
    })?;
    let workspace = match workspace {
        SessionWorkspace::NewWorktree { base_branch } => {
            if project.is_projectless() {
                anyhow::bail!("a projectless task cannot create a Git worktree");
            }
            let created = match workspace_client.request(
                launcher_client::WorkspaceOperation::CreateWorktree {
                    project_path: project.path.clone(),
                    project_id: project.id,
                    session_id,
                    prompt: prompt.to_owned(),
                    base_branch,
                },
            )? {
                launcher_client::WorkspaceResult::WorktreeCreated { worktree } => worktree,
                _ => anyhow::bail!("the daemon returned an invalid worktree response"),
            };
            SessionWorkspace::Worktree {
                path: created.path,
                branch: created.branch,
            }
        }
        workspace => workspace,
    };
    let project_path = workspace.path().unwrap_or(&project.path).to_path_buf();

    // Process startup can synchronously resolve executables, bind sockets,
    // and spawn children. It belongs behind the same animated preparation
    // boundary as Git work, otherwise the last spinner frame visibly freezes
    // just before Stop appears.
    Ok(launch_in_workspace(workspace, project_path, driver_start))
}

fn launch_still_matches(
    started: (ProviderKind, &DriverStartOptions),
    current: (ProviderKind, &DriverStartOptions),
) -> bool {
    started == current
}

fn launch_in_workspace(
    workspace: SessionWorkspace,
    cwd: PathBuf,
    driver_start: Option<anyhow::Result<DriverStartRequest>>,
) -> PreparedSubmission {
    let mut started_with = None;
    let driver = driver_start.map(|request| {
        request.and_then(|mut request| {
            request.options.cwd = cwd.clone();
            started_with = Some((request.provider, request.options.clone()));
            start_driver(request, cwd)
        })
    });
    PreparedSubmission {
        workspace,
        started_with,
        driver,
    }
}

/// Everything a response fork needs after the click has been accepted.
///
/// The session is a point-in-time snapshot: provider branching may take long
/// enough for the user to navigate elsewhere, but the resulting task must
/// still end at the response they chose. Provider RPCs, process startup,
/// and native transcript I/O are performed by
/// [`perform_response_fork`] on the background executor.
struct ResponseForkRequest {
    workspace_client: launcher_client::WorkspaceClient,
    source: AgentSession,
    source_workspace_path: PathBuf,
    fork_title: String,
    turn_count: usize,
    provider_turn_count: usize,
    turns_to_remove: usize,
    binary: Option<PathBuf>,
    driver: Option<DriverHandle>,
    driver_start: Option<DriverStartRequest>,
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

struct PreparedResponseFork {
    committed: bool,
    forked: AgentSession,
    prepared_driver: Option<PreparedDriver>,
}

type ProviderForkResult = (
    ProviderResumeCursor,
    Option<HashMap<String, String>>,
    Option<PreparedDriver>,
);

fn fork_response_with_driver(
    request: &mut ResponseForkRequest,
) -> anyhow::Result<(ProviderResumeCursor, Option<PreparedDriver>)> {
    let provider = request.source.provider;
    let mut prepared_driver = None;
    let driver = if let Some(driver) = request.driver.as_ref() {
        driver.clone()
    } else {
        let start = request.driver_start.take().ok_or_else(|| {
            anyhow::anyhow!(tr!(
                "errors.provider_not_found",
                provider = provider.display_name()
            ))
        })?;
        let prepared = start_driver(start, request.source_workspace_path.clone())?;
        let driver = prepared.handle.clone();
        prepared_driver = Some(prepared);
        driver
    };
    Ok((driver.fork(request.turns_to_remove)?, prepared_driver))
}

fn perform_response_fork(mut request: ResponseForkRequest) -> Result<PreparedResponseFork, String> {
    let provider = request.source.provider;
    let native_fork = (|| -> anyhow::Result<ProviderForkResult> {
        match provider {
            ProviderKind::Claude => {
                let ProviderResumeCursor::Claude {
                    session_id: native_session_id,
                    ..
                } = request.source.provider_cursor.as_ref().ok_or_else(|| {
                    anyhow::anyhow!(tr!(
                        "errors.provider_native_session_unavailable",
                        provider = "Claude"
                    ))
                })?
                else {
                    anyhow::bail!(tr!(
                        "errors.provider_native_session_unavailable",
                        provider = "Claude"
                    ));
                };
                let resume_at = request
                    .source
                    .turns
                    .get(request.turn_count.saturating_sub(1))
                    .and_then(|turn| turn.provider_resume_at.clone());
                let fork = request.workspace_client.fork_provider_session(
                    launcher_client::provider_session::ProviderSessionForkRequest::Claude {
                        session_id: native_session_id.clone(),
                        resume_at,
                        turn_count: request.provider_turn_count,
                        title: request.fork_title.clone(),
                    },
                )?;
                Ok((fork.cursor, Some(fork.message_ids), None))
            }
            ProviderKind::Codex => {
                if !matches!(
                    request.source.provider_cursor.as_ref(),
                    Some(ProviderResumeCursor::Codex { .. })
                ) {
                    anyhow::bail!(tr!(
                        "errors.provider_native_thread_unavailable",
                        provider = "Codex"
                    ));
                }
                let (cursor, prepared_driver) = fork_response_with_driver(&mut request)?;
                Ok((cursor, None, prepared_driver))
            }
            ProviderKind::DeepSeek => {
                if !matches!(
                    request.source.provider_cursor.as_ref(),
                    Some(ProviderResumeCursor::DeepSeek { .. })
                ) {
                    anyhow::bail!(tr!(
                        "errors.provider_native_session_unavailable",
                        provider = "DeepSeek Harness"
                    ));
                }
                let (cursor, prepared_driver) = fork_response_with_driver(&mut request)?;
                Ok((cursor, None, prepared_driver))
            }
            ProviderKind::Antigravity => Ok((
                request
                    .workspace_client
                    .fork_provider_session(
                        launcher_client::provider_session::ProviderSessionForkRequest::Antigravity {
                            source: request.source.clone(),
                            turn_count: request.turn_count,
                        },
                    )?
                    .cursor,
                None,
                None,
            )),
            ProviderKind::Cursor => Ok((
                request
                    .workspace_client
                    .fork_provider_session(
                        launcher_client::provider_session::ProviderSessionForkRequest::Cursor {
                            source: request.source.clone(),
                            turn_count: request.turn_count,
                        },
                    )?
                    .cursor,
                None,
                None,
            )),
            ProviderKind::Amp => {
                let Some(ProviderResumeCursor::Amp {
                    thread_id: native_thread_id,
                    fork_context,
                }) = request.source.provider_cursor.as_ref()
                else {
                    anyhow::bail!(tr!(
                        "errors.provider_native_thread_unavailable",
                        provider = "Amp"
                    ));
                };
                let binary = request.binary.as_deref().ok_or_else(|| {
                    anyhow::anyhow!(tr!("errors.provider_not_installed", provider = "Amp"))
                })?;
                Ok((
                    request
                        .workspace_client
                        .fork_provider_session(
                            launcher_client::provider_session::ProviderSessionForkRequest::Amp {
                                binary: binary.to_owned(),
                                cwd: request.source_workspace_path.clone(),
                                thread_id: native_thread_id.clone(),
                                fork_context: fork_context.clone(),
                                turn_count: request.provider_turn_count,
                            },
                        )?
                        .cursor,
                    None,
                    None,
                ))
            }
            ProviderKind::OpenCode => {
                let Some(ProviderResumeCursor::OpenCode {
                    session_id: native_session_id,
                    ..
                }) = request.source.provider_cursor.as_ref()
                else {
                    anyhow::bail!(tr!(
                        "errors.provider_native_session_unavailable",
                        provider = "OpenCode"
                    ));
                };
                let binary = request.binary.as_deref().ok_or_else(|| {
                    anyhow::anyhow!(tr!("errors.provider_not_installed", provider = "OpenCode"))
                })?;
                Ok((
                    request
                        .workspace_client
                        .fork_provider_session(
                            launcher_client::provider_session::ProviderSessionForkRequest::OpenCode {
                                binary: binary.to_owned(),
                                session_id: native_session_id.clone(),
                                turn_count: request.provider_turn_count,
                            },
                        )?
                        .cursor,
                    None,
                    None,
                ))
            }
            ProviderKind::Grok => {
                let Some(ProviderResumeCursor::Grok {
                    session_id: native_session_id,
                }) = request.source.provider_cursor.as_ref()
                else {
                    anyhow::bail!(tr!(
                        "errors.provider_native_session_unavailable",
                        provider = "Grok"
                    ));
                };
                let binary = request.binary.as_deref().ok_or_else(|| {
                    anyhow::anyhow!(tr!(
                        "errors.provider_not_installed",
                        provider = "Grok Build"
                    ))
                })?;
                Ok((
                    request
                        .workspace_client
                        .fork_provider_session(
                            launcher_client::provider_session::ProviderSessionForkRequest::Grok {
                                binary: binary.to_owned(),
                                cwd: request.source_workspace_path.clone(),
                                session_id: native_session_id.clone(),
                                turn_count: request.provider_turn_count,
                            },
                        )?
                        .cursor,
                    None,
                    None,
                ))
            }
            ProviderKind::Pi => {
                if !matches!(
                    request.source.provider_cursor.as_ref(),
                    Some(ProviderResumeCursor::Pi {
                        session_file: Some(_),
                        ..
                    })
                ) {
                    anyhow::bail!(tr!(
                        "errors.provider_session_file_unavailable",
                        provider = "Pi"
                    ));
                }
                let (cursor, prepared_driver) = fork_response_with_driver(&mut request)?;
                Ok((cursor, None, prepared_driver))
            }
            ProviderKind::OhMyPi => {
                if !matches!(
                    request.source.provider_cursor.as_ref(),
                    Some(ProviderResumeCursor::OhMyPi {
                        session_file: Some(_),
                        ..
                    })
                ) {
                    anyhow::bail!(tr!(
                        "errors.provider_session_file_unavailable",
                        provider = "Oh My Pi"
                    ));
                }
                let (cursor, prepared_driver) = fork_response_with_driver(&mut request)?;
                Ok((cursor, None, prepared_driver))
            }
            // Unreachable through the UI, which hides branching for providers
            // that answer `supports_conversation_fork` with false.
            ProviderKind::Fx | ProviderKind::Kimi => anyhow::bail!(tr!(
                "errors.provider_turn_branching_unsupported",
                provider = provider.display_name()
            )),
        }
    })();

    let (provider_cursor, claude_message_ids, prepared_driver) =
        native_fork.map_err(|error| tr!("errors.fork_task", error = error))?;
    let Some(mut forked) =
        request
            .source
            .fork_through_turn(request.turn_count, provider_cursor, &request.fork_title)
    else {
        return Err(tr!("session.response_cannot_copy"));
    };
    if let Some(message_ids) = claude_message_ids {
        for turn in &mut forked.turns {
            if let Some(message_id) = turn.provider_resume_at.as_mut()
                && let Some(remapped) = message_ids.get(message_id)
            {
                *message_id = remapped.clone();
            }
        }
    }

    Ok(PreparedResponseFork {
        committed: false,
        forked,
        prepared_driver,
    })
}

impl Launcher {
    pub(super) fn restart_task_state_sync(&self) {
        let clients = self.daemon.subscribe_clients();
        let results = self.task_state_sync_tx.clone();
        let settings_tx = self.daemon_settings_sync_tx.clone();
        let provider_config_tx = self.daemon_provider_config_tx.clone();
        let quota_tx = self.daemon_quota_tx.clone();
        let event_wake = self.event_wake_tx.clone();
        std::thread::Builder::new()
            .name("launcher-task-state-sync".into())
            .spawn(move || {
                let Ok(mut client) = clients.recv() else {
                    return;
                };
                loop {
                    while let Ok(newer) = clients.try_recv() {
                        client = newer;
                    }
                    let revisions = client.subscribe_task_state();
                    let settings_revisions = client.subscribe_settings_changes();
                    let provider_config_changes = client.subscribe_provider_config_changes();
                    let quota_updates = client.subscribe_quota_updates();
                    let mut result =
                        load_remote_task_state(&client, true).map_err(|error| error.to_string());
                    if !client.is_disconnected() {
                        if let Ok(launcher_client::ResponsePayload::Settings { settings }) = client
                            .request(
                                Uuid::nil(),
                                Uuid::nil(),
                                launcher_client::Command::GetSettings,
                            )
                        {
                            let _ = settings_tx.send((client.clone(), settings));
                        }
                        if let Ok(snapshot) = &mut result
                            && let Ok(launcher_client::ResponsePayload::ComposerDrafts { drafts }) =
                                client.request(
                                    Uuid::nil(),
                                    Uuid::nil(),
                                    launcher_client::Command::LoadComposerDrafts,
                                )
                        {
                            snapshot.drafts = Some(drafts);
                        }
                    }
                    if results.send(result).is_err() {
                        return;
                    }
                    signal_event_pump(&event_wake);
                    client = loop {
                        crossbeam_channel::select! {
                            recv(clients) -> replacement => {
                                let Ok(mut replacement) = replacement else {
                                    return;
                                };
                                while let Ok(newer) = clients.try_recv() {
                                    replacement = newer;
                                }
                                break replacement;
                            }
                            recv(revisions) -> revision => {
                                if revision.is_err() {
                                    // Managed replacement publishes the new
                                    // client after the old socket closes. Wait
                                    // for that publication instead of exiting
                                    // the task-state sync worker permanently.
                                    let Ok(replacement) = clients.recv() else {
                                        return;
                                    };
                                    break replacement;
                                }
                                while revisions.try_recv().is_ok() {}
                                let result = load_remote_task_state(&client, false)
                                    .map_err(|error| error.to_string());
                                if results.send(result).is_err() {
                                    return;
                                }
                                signal_event_pump(&event_wake);
                            }
                            recv(settings_revisions) -> revision => {
                                if revision.is_err() {
                                    let Ok(replacement) = clients.recv() else {
                                        return;
                                    };
                                    break replacement;
                                }
                                while settings_revisions.try_recv().is_ok() {}
                                if let Ok(launcher_client::ResponsePayload::Settings { settings }) =
                                    client.request(
                                        Uuid::nil(),
                                        Uuid::nil(),
                                        launcher_client::Command::GetSettings,
                                    )
                                {
                                    if settings_tx.send((client.clone(), settings)).is_err() {
                                        return;
                                    }
                                    signal_event_pump(&event_wake);
                                }
                            }
                            recv(provider_config_changes) -> provider => {
                                let Ok(provider) = provider else {
                                    let Ok(replacement) = clients.recv() else {
                                        return;
                                    };
                                    break replacement;
                                };
                                if provider_config_tx.send((client.clone(), provider)).is_err() {
                                    return;
                                }
                                signal_event_pump(&event_wake);
                            }
                            recv(quota_updates) -> provider => {
                                let Ok(provider) = provider else {
                                    let Ok(replacement) = clients.recv() else {
                                        return;
                                    };
                                    break replacement;
                                };
                                if quota_tx.send((client.clone(), provider)).is_err() {
                                    return;
                                }
                                signal_event_pump(&event_wake);
                            }
                        }
                    };
                }
            })
            .inspect_err(|error| launcher_diagnostics::failed("state.sync_start_failed", error))
            .ok();
    }

    fn drain_daemon_settings_sync_events(&mut self, cx: &mut Context<Self>) -> bool {
        let mut latest = None;
        while let Ok((source, settings)) = self.daemon_settings_sync_events.try_recv() {
            if !source.is_disconnected() && source.same_connection(&self.daemon.client()) {
                latest = Some(settings);
            }
        }
        let Some(settings) = latest else {
            return false;
        };
        if self.daemon.has_pending_settings() {
            // A reconnect or the echo of an earlier toggle can precede
            // the latest write's ACK. Keep the local edit until then.
            return false;
        }
        let providers_changed = self.state.disabled_providers != settings.disabled_providers
            || self.state.provider_binary_overrides != settings.provider_binary_overrides;
        self.daemon.sync_observed_settings(settings.clone());
        self.state.apply_daemon_settings(settings);
        if cx.active_window().is_some()
            && self.active_page.is_none()
            && self.selected_session().is_some_and(|s| s.detail_loaded)
        {
            self.clear_selected_session_unread();
        }
        if providers_changed {
            self.sync_quota_availability(cx);
            self.refresh_provider_detection(None);
            self.provider_page.invalidate_inspections();
            self.invalidate_composer_sources(cx);
            if let Some(AppPage::Provider(provider)) = self.active_page {
                self.ensure_provider_inspection(provider, true, cx);
            }
        }
        true
    }

    fn drain_daemon_provider_config_events(&mut self, cx: &mut Context<Self>) -> bool {
        let mut updated = HashSet::new();
        while let Ok((source, provider)) = self.daemon_provider_config_events.try_recv() {
            if !source.is_disconnected() && source.same_connection(&self.daemon.client()) {
                updated.insert(provider);
            }
        }
        if updated.is_empty() {
            return false;
        }
        self.provider_page.invalidate_inspections();
        self.invalidate_composer_sources(cx);
        if let Some(AppPage::Provider(active)) = self.active_page
            && updated.contains(&active)
        {
            self.ensure_provider_inspection(active, true, cx);
        }
        true
    }

    fn drain_daemon_quota_events(&mut self, cx: &mut Context<Self>) -> bool {
        let mut updated = HashSet::new();
        while let Ok((source, provider)) = self.daemon_quota_events.try_recv() {
            if !source.is_disconnected() && source.same_connection(&self.daemon.client()) {
                updated.insert(provider);
            }
        }
        if updated.is_empty() {
            return false;
        }
        let mut reload_chart = false;
        let selected_session_provider = self.selected_session().map(|session| session.provider);
        for provider in updated {
            if !self.provider_enabled(provider) {
                continue;
            }
            if self.is_viewing_quota() {
                reload_chart |= self.quota_page.provider == Some(provider)
                    || self.quota_page.has_observations.get(&provider) != Some(&true);
            }
            // Pull the freshly cached snapshot from the daemon (no upstream
            // probe) if this provider is visible in the composer or Quota page.
            if (selected_session_provider == Some(provider)
                || self.quota_page.provider == Some(provider))
                && !self.plan_usage_pending.contains_key(&provider)
            {
                self.refresh_plan_usage_for(provider, false, cx);
            }
        }
        if reload_chart {
            self.load_quota_history(cx);
        }
        self.is_viewing_quota()
    }

    fn drain_task_state_sync_events(&mut self, cx: &mut Context<Self>) -> bool {
        let mut latest: Option<Result<RemoteTaskStateSnapshot, String>> = None;
        while let Ok(result) = self.task_state_sync_events.try_recv() {
            if let Some(Ok(previous)) = latest.take()
                && (previous.reconnected || !previous.resync.is_empty())
            {
                self.apply_remote_task_state(previous, cx);
            }
            latest = Some(result);
        }
        let Some(result) = latest else {
            return false;
        };
        match result {
            Ok(snapshot) => {
                self.apply_remote_task_state(snapshot, cx);
                true
            }
            Err(error) => {
                let mut event = Diagnostic::new("state.sync_failed");
                event.classify_only(&error);
                event.error();
                false
            }
        }
    }

    fn apply_remote_task_state(
        &mut self,
        mut snapshot: RemoteTaskStateSnapshot,
        cx: &mut Context<Self>,
    ) {
        if snapshot.source.as_ref().is_some_and(|client| {
            client.is_disconnected() || !client.same_connection(&self.daemon.client())
        }) {
            return;
        }
        if let Some(client) = &snapshot.source
            && self.host_images.reconnect(client, cx)
        {
            self.reconnect_editor_drafts(client, cx);
            self.terminal_page.clear_directory_terminals();
            self.command_palette_host_changed(cx);
            self.provider_versions.clear();
            self.refresh_provider_detection(None);
            self.computer_peer = client.clone();
            self.computer_permissions = ComputerPermissions::default();
            self.computer_permission_request_pending = false;
            self.request_computer_permissions(false, cx);
            self.provider_page.invalidate_inspections();
            self.invalidate_composer_sources(cx);
            if let Some(AppPage::Provider(provider)) = self.active_page {
                self.ensure_provider_inspection(provider, true, cx);
            }
        }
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
        if (!snapshot.resync.is_empty() || !recheck.is_empty())
            && let Some(client) = snapshot.source.clone()
        {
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
            cx.spawn(async move |_, cx| {
                cx.background_executor()
                    .spawn(async move {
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
                    .await;
            })
            .detach();
        }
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
                        self.user_input_answer
                            .update(cx, |input, cx| input.clear(cx));
                    }
                }
            }
        }
        if selected_refreshed {
            self.reset_visible_state();
            self.reset_transcript_rows(self.transcript_row_count());
        }
        let runtime_ids = self
            .runtimes
            .keys()
            .chain(&self.promptless_runtime_starts)
            .copied()
            .collect::<HashSet<_>>();
        let removed = merge_remote_session_catalog(
            &mut self.state.sessions,
            snapshot.sessions,
            |session_id| runtime_ids.contains(&session_id),
        );
        for session_id in &removed {
            self.runtime_attach_pending.remove(session_id);
            self.runtime_attach_misses.remove(session_id);
            self.runtimes.remove(session_id);
            self.background_work.remove(session_id);
            self.remove_right_panel_session_state(*session_id);
            self.task_switcher.remove(*session_id);
        }
        self.state.projects = snapshot.projects;
        if initial {
            let requested = self.state.selected_session.take();
            if let Some(id) = requested
                .filter(|id| self.state.sessions.iter().any(|s| s.id == *id))
                .or_else(|| {
                    self.state
                        .sessions
                        .iter()
                        .max_by_key(|s| s.updated_at)
                        .map(|s| s.id)
                })
            {
                self.select_session(id, cx);
            } else if let Some(id) = self.state.projects.first().map(|project| project.id) {
                self.state.selected_project = Some(id);
                self.create_session_for(id, self.state.last_provider, cx);
            }
        }

        let attach = self
            .state
            .sessions
            .iter()
            .filter(|session| {
                session.status.is_busy()
                    || (self.state.selected_session == Some(session.id) && session.has_started())
            })
            .map(|session| session.id)
            .collect::<Vec<_>>();
        for session_id in attach {
            self.start_runtime_attachment(session_id, cx);
        }

        if self.state.selected_session.is_some_and(|selected| {
            !self
                .state
                .sessions
                .iter()
                .any(|session| session.id == selected)
        }) {
            let previous_project = self.state.selected_project;
            self.state.selected_session = None;
            let next = self
                .state
                .sessions
                .iter()
                .filter(|session| {
                    previous_project.is_none_or(|project| session.project_id == project)
                })
                .max_by_key(|session| session.updated_at)
                .map(|session| session.id)
                .or_else(|| {
                    self.state
                        .sessions
                        .iter()
                        .max_by_key(|session| session.updated_at)
                        .map(|session| session.id)
                });
            if let Some(next) = next {
                self.select_session(next, cx);
            } else if let Some(project_id) = self
                .state
                .selected_project
                .filter(|project_id| {
                    self.state
                        .projects
                        .iter()
                        .any(|project| project.id == *project_id)
                })
                .or_else(|| self.state.projects.first().map(|project| project.id))
            {
                self.state.selected_project = Some(project_id);
                self.create_session_for(project_id, self.state.last_provider, cx);
            }
        }
    }

    pub(super) fn start_runtime_attachment(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        if self.runtimes.contains_key(&session_id)
            || self.promptless_runtime_starts.contains(&session_id)
            || !self.runtime_attach_pending.insert(session_id)
        {
            return;
        }
        let daemon = self.daemon.clone();
        let event_wake = self.event_wake_tx.clone();
        let started = Instant::now();
        cx.spawn(async move |launcher, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    // Either read can be refused during a burst of attachments.
                    // There may be no new event to wake an unanswered session.
                    // A refusal never counts as evidence of an orphan.
                    for delay in [250, 1000, 2000] {
                        let result = attach_driver(daemon.clone(), session_id, event_wake.clone());
                        if !matches!(&result, Err(error) if error.to_string() == launcher_protocol::REQUEST_QUEUE_FULL) {
                            return result;
                        }
                        smol::Timer::after(Duration::from_millis(delay)).await;
                    }
                    attach_driver(daemon, session_id, event_wake)
                })
                .await;
            let _ = launcher.update(cx, move |launcher, cx| {
                launcher.finish_runtime_attachment(session_id, started, result, cx);
            });
        })
        .detach();
    }

    fn finish_runtime_attachment(
        &mut self,
        session_id: Uuid,
        started: Instant,
        result: anyhow::Result<Option<(AgentSession, PreparedDriver)>>,
        cx: &mut Context<Self>,
    ) {
        if !self.runtime_attach_pending.remove(&session_id) {
            return;
        }
        match result {
            Ok(Some((session, prepared))) => {
                self.runtime_attach_misses.remove(&session_id);
                let Some(index) = self
                    .state
                    .sessions
                    .iter()
                    .position(|candidate| candidate.id == session_id)
                else {
                    return;
                };
                if !self.runtimes.contains_key(&session_id) {
                    let mut event = Diagnostic::scoped(
                        "desktop.runtime_attached",
                        session_id,
                        prepared.runtime_id,
                    );
                    event.turn = session.active_turn_id();
                    event.provider = Some(session.provider.id());
                    event.elapsed_ms = Some(started.elapsed().as_millis() as u64);
                    event.emit();
                    if self
                        .store
                        .may_replace_session(&self.state, session_id, started)
                    {
                        self.state.sessions[index] = session;
                    }
                    self.install_prepared_driver(session_id, prepared);
                    if let Some(runtime) = self.runtimes.get_mut(&session_id) {
                        runtime.stream_phase = restored_stream_phase(&self.state.sessions[index]);
                    }
                    if self.state.selected_session == Some(session_id) {
                        self.reset_visible_state();
                        self.reset_transcript_rows(self.transcript_row_count());
                    }
                    cx.notify();
                }
            }
            Ok(None) => {
                let busy = self
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .is_some_and(|session| session.status.is_busy());
                if !busy {
                    self.runtime_attach_misses.remove(&session_id);
                    return;
                }
                let misses = self.runtime_attach_misses.entry(session_id).or_default();
                *misses = misses.saturating_add(1);
                if *misses < 4 {
                    cx.spawn(async move |launcher, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(250))
                            .await;
                        let _ = launcher.update(cx, |launcher, cx| {
                            launcher.start_runtime_attachment(session_id, cx);
                        });
                    })
                    .detach();
                } else {
                    self.runtime_attach_misses.remove(&session_id);
                    self.interrupt_orphaned_runtime(session_id, cx);
                }
            }
            Err(error) => {
                let mut event =
                    Diagnostic::scoped("desktop.attach_failed", session_id, Uuid::nil());
                event.elapsed_ms = Some(started.elapsed().as_millis() as u64);
                event.classify_error_only(error.root_cause());
                event.error();
            }
        }
    }

    fn interrupt_orphaned_runtime(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        if let Some(session) = self.state.session_mut(session_id) {
            if !session.status.is_busy() {
                return;
            }
            let mut event = Diagnostic::scoped("desktop.runtime_orphaned", session_id, Uuid::nil());
            event.provider = Some(session.provider.id());
            event.turn = session.active_turn_id();
            event.runtime = session.runtime_event_cursor.map(|cursor| cursor.runtime_id);
            event.warn();
            session.status = SessionStatus::Idle;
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
        if self.state.selected_session == Some(session_id) {
            self.reset_visible_state();
            self.reset_transcript_rows(self.transcript_row_count());
        }
        self.save();
        cx.notify();
    }

    pub fn composer_focus(&self, cx: &App) -> FocusHandle {
        self.composer.read(cx).focus()
    }

    pub(super) fn selected_project(&self) -> Option<&Project> {
        let id = self.state.selected_project?;
        self.state.projects.iter().find(|project| project.id == id)
    }

    pub(super) fn selected_session(&self) -> Option<&AgentSession> {
        let id = self.state.selected_session?;
        self.state.sessions.iter().find(|session| session.id == id)
    }

    pub(super) fn finish_active_turn(
        &mut self,
        session_id: Uuid,
        status: TurnStatus,
    ) -> Option<(Uuid, usize)> {
        self.state
            .session_mut(session_id)?
            .finish_active_turn(status)
    }

    /// The directory every filesystem and provider operation for `session`
    /// must use. A not-yet-materialized worktree draft deliberately reads the
    /// local checkout until its first submission creates the isolated copy.
    pub(super) fn workspace_path_for_session<'a>(
        &'a self,
        session: &'a AgentSession,
    ) -> Option<&'a std::path::Path> {
        let project = self
            .state
            .projects
            .iter()
            .find(|project| project.id == session.project_id)?;
        Some(session.workspace.path().unwrap_or(&project.path))
    }

    pub(super) fn selected_workspace_path(&self) -> Option<&std::path::Path> {
        let session = self.selected_session()?;
        self.workspace_path_for_session(session)
    }

    /// Marks the session for the next save; see `PersistedState::session_mut`.
    pub(super) fn selected_session_mut(&mut self) -> Option<&mut AgentSession> {
        let id = self.state.selected_session?;
        self.state.session_mut(id)
    }

    pub(super) fn selected_runtime(&self) -> Option<&SessionRuntime> {
        self.runtimes.get(&self.state.selected_session?)
    }

    pub(super) fn provider_probe(&self, provider: ProviderKind) -> Option<&ProviderProbe> {
        self.probes.iter().find(|probe| probe.provider == provider)
    }

    pub(super) fn request_provider_model_discovery(&mut self, provider: ProviderKind) {
        if self.provider_actions.contains_key(&provider)
            || !provider.supports_model_discovery()
            || self.provider_model_discoveries.contains(&provider)
        {
            return;
        }
        let Some(probe) = self
            .provider_probe(provider)
            .filter(|probe| probe.installed)
            .cloned()
        else {
            return;
        };
        self.provider_model_discoveries.insert(provider);
        self.provider_catalog_generation += 1;
        let generation = self.provider_catalog_generation;
        self.provider_model_discoveries_pending
            .insert(provider, generation);
        let provider_probe_tx = self.provider_probe_tx.clone();
        let event_wake = self.event_wake_tx.clone();
        let daemon = self.daemon.client();
        let binary_override = self.state.provider_binary_overrides.get(&provider).cloned();
        if std::thread::Builder::new()
            .name(format!("launcher-{}-model-discovery", provider.id()))
            .spawn(move || {
                let discovered = match daemon.request(
                    Uuid::nil(),
                    Uuid::nil(),
                    launcher_client::Command::ProbeProvider {
                        provider,
                        binary_override,
                        discover_models: true,
                        probe_version: false,
                    },
                ) {
                    Ok(launcher_client::ResponsePayload::ProviderProbe { probe, .. }) => probe,
                    _ => probe,
                };
                if provider_probe_tx
                    .send((daemon, generation, discovered))
                    .is_ok()
                {
                    signal_event_pump(&event_wake);
                }
            })
            .is_err()
        {
            self.provider_model_discoveries.remove(&provider);
            self.provider_model_discoveries_pending.remove(&provider);
        }
    }

    /// Re-run one provider's model-owned catalog discovery, for selectors whose
    /// contents can change while Launcher stays open — models the user just
    /// authored in a provider's config, or DeepSeek's custom agent presets.
    /// The stale catalog stays on screen until the fresh probe lands, so an
    /// open menu never blanks into a loading state while it refreshes.
    pub(super) fn refresh_provider_model_discovery(&mut self, provider: ProviderKind) {
        if self
            .provider_model_discoveries_pending
            .contains_key(&provider)
        {
            return;
        }
        self.provider_model_discoveries.remove(&provider);
        self.request_provider_model_discovery(provider);
    }

    pub(super) fn provider_action_available(
        &self,
        provider: ProviderKind,
        action: ProviderAction,
    ) -> bool {
        self.provider_probe(provider)
            .is_some_and(|probe| probe.installed)
            && !self.provider_actions.contains_key(&provider)
            && self.provider_detection_remaining == 0
            && !self
                .provider_model_discoveries_pending
                .contains_key(&provider)
            && match action {
                ProviderAction::Restart | ProviderAction::UpdateClient => {
                    !self.provider_version_probes_pending.contains(&provider)
                }
                ProviderAction::RefreshModels => provider.supports_model_discovery(),
            }
    }

    pub(super) fn cancel_provider_update(
        &mut self,
        provider: ProviderKind,
        cx: &mut Context<Self>,
    ) {
        let Some(progress) = self.provider_update_progress.get_mut(&provider) else {
            return;
        };
        if !progress.can_cancel() {
            return;
        }
        progress.cancelling = true;
        let request = progress.request;
        let client = self.daemon.client();
        cx.spawn(async move |this, cx| {
            let result = async {
                client
                    .request_control(
                        Uuid::nil(),
                        Uuid::nil(),
                        launcher_client::Command::CancelProviderUpdate {
                            provider,
                            update_request_id: request,
                        },
                    )?
                    .await
            }
            .await;
            if let Err(error) = result {
                let _ = this.update(cx, |this, cx| {
                    if let Some(current) = this.provider_update_progress.get_mut(&provider)
                        && current.request == request
                        && current.cancelling
                    {
                        current.cancelling = false;
                        this.show_toast(error.to_string());
                        cx.notify();
                    }
                });
            }
        })
        .detach();
        cx.notify();
    }

    pub(super) fn run_provider_action(
        &mut self,
        provider: ProviderKind,
        action: ProviderAction,
        cx: &mut Context<Self>,
    ) {
        if !self.provider_action_available(provider, action) {
            return;
        }
        let Some(path) = self
            .provider_probe(provider)
            .and_then(|probe| probe.path.clone())
        else {
            return;
        };
        let binary_override = self.state.provider_binary_overrides.get(&provider).cloned();
        self.provider_actions.insert(provider, action);
        let daemon = self.daemon.client();
        let (progress_tx, progress_rx) = smol::channel::bounded(2);
        let progress_task = (action == ProviderAction::UpdateClient).then(|| {
            cx.spawn(async move |this, cx| {
                while let Ok((request, stage)) = progress_rx.recv().await {
                    if this
                        .update(cx, |this, cx| {
                            this.provider_update_progress.insert(
                                provider,
                                ProviderUpdateProgress {
                                    request,
                                    stage,
                                    cancelling: false,
                                },
                            );
                            cx.notify();
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
        });
        let expected_path = path.clone();
        let selected_binary = binary_override.clone();
        cx.spawn(async move |this, cx| {
            use launcher_client::{Command, ResponsePayload};
            let result = cx
                .background_executor()
                .spawn(async move {
                    match action {
                        ProviderAction::Restart => daemon.request(
                            Uuid::nil(),
                            Uuid::nil(),
                            Command::ProbeProvider {
                                provider,
                                binary_override: selected_binary,
                                discover_models: false,
                                probe_version: true,
                            },
                        ),
                        ProviderAction::UpdateClient => {
                            daemon.update_provider_client(provider, expected_path, progress_tx)
                        }
                        ProviderAction::RefreshModels => daemon.request(
                            Uuid::nil(),
                            Uuid::nil(),
                            Command::RefreshProviderModels {
                                provider,
                                binary_override: selected_binary,
                            },
                        ),
                    }
                })
                .await;
            // A late progress frame cannot overwrite this result or a retry.
            drop(progress_task);
            let _ = this.update(cx, |this, cx| {
                this.provider_actions.remove(&provider);
                this.provider_update_progress.remove(&provider);
                cx.notify();
                if this.state.provider_binary_overrides.get(&provider) != binary_override.as_ref()
                    || this
                        .provider_probe(provider)
                        .and_then(|probe| probe.path.as_ref())
                        != Some(&path)
                {
                    this.refresh_provider_detection(Some(provider));
                    return;
                }
                let name = provider.display_name();
                let (result, failure) = match result {
                    Ok(ResponsePayload::ProviderProbe { probe, version }) => {
                        (Ok((probe, version)), None)
                    }
                    Ok(ResponsePayload::ProviderUpdateFailed {
                        probe,
                        version,
                        failure,
                    }) if action == ProviderAction::UpdateClient => {
                        (Ok((probe, version)), Some(failure))
                    }
                    Ok(_) => (Err(anyhow::anyhow!("Unexpected provider response")), None),
                    Err(error) => (Err(error), None),
                };
                if let Ok((probe, _)) = &result
                    && this
                        .provider_probe(provider)
                        .is_some_and(|old| old.instance_id != probe.instance_id)
                {
                    this.reset_instance_quota(provider);
                    this.provider_page.invalidate_models(provider);
                    if let Some(old) = this.probes.iter_mut().find(|p| p.provider == provider) {
                        old.clone_from(probe);
                    }
                }
                match (action, result) {
                    (ProviderAction::Restart, Ok((probe, version))) => {
                        if probe.path.as_ref() != Some(&path) {
                            this.refresh_provider_detection(Some(provider));
                            this.show_toast(tr!("errors.provider_not_found", provider = name));
                            return;
                        }
                        this.provider_versions.insert(provider, version);
                        this.restart_provider_runtimes(provider, cx);
                    }
                    (ProviderAction::Restart, Err(error)) => this.show_toast(tr!(
                        "models.restart_failed",
                        provider = name,
                        error = error.to_string()
                    )),
                    (ProviderAction::UpdateClient, Ok((probe, version))) => {
                        this.provider_versions.insert(provider, version);
                        if let Some(existing) =
                            this.probes.iter_mut().find(|p| p.provider == provider)
                        {
                            existing.path = probe.path;
                            existing.installed = probe.installed;
                        }
                        if let Some(failure) = failure {
                            use launcher_client::ProviderUpdateFailure::*;
                            let version = this.provider_versions[&provider]
                                .as_ref()
                                .map(|v| format!("v{v}"))
                                .unwrap_or_else(|| tr!("models.version_unknown"));
                            let message = match failure {
                                Cancelled => tr!(
                                    "models.update_cancelled",
                                    provider = name,
                                    version = version
                                ),
                                TimedOut => {
                                    tr!("models.update_timeout", provider = name, version = version)
                                }
                                Failed { message } => {
                                    tr!("models.update_failed", provider = name, error = message)
                                }
                            };
                            this.show_warning_toast(message);
                        } else {
                            this.show_success_toast(tr!("models.client_updated", provider = name));
                            this.refresh_provider_model_discovery(provider);
                        }
                    }
                    (ProviderAction::RefreshModels, Ok((probe, _))) => {
                        this.provider_page.invalidate_models(provider);
                        let count = probe.models.len();
                        if let Some(existing) =
                            this.probes.iter_mut().find(|p| p.provider == provider)
                        {
                            *existing = probe;
                        }
                        if this.model_picker_tab == ModelPickerTab::Provider(provider)
                            && this.model_search.read(cx).content().trim().is_empty()
                        {
                            this.model_picker_highlight = None;
                            this.reveal_selected_picker_model();
                        }
                        this.show_success_toast(tr!(
                            "models.refreshed",
                            provider = name,
                            count = count
                        ));
                    }
                    (ProviderAction::RefreshModels, Err(error)) => this.show_toast(tr!(
                        "models.refresh_failed",
                        provider = name,
                        error = error.to_string()
                    )),
                    (ProviderAction::UpdateClient, Err(error)) => this.show_toast(tr!(
                        "models.update_failed",
                        provider = name,
                        error = error.to_string()
                    )),
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Start replaces the daemon runtime for one session and assigns a new
    /// event stream. Only replace drivers attached here. An unattached driver
    /// may belong to a different desktop or browser client.
    fn restart_provider_runtimes(&mut self, provider: ProviderKind, cx: &mut Context<Self>) {
        let name = provider.display_name();
        let Some(targets) = provider_restart_targets(
            &self.state.sessions,
            provider,
            |id| self.runtimes.contains_key(&id),
            |id| {
                self.session_has_live_background_work(id)
                    || self.submission_preparations.contains_key(&id)
                    || self.response_fork_preparations.contains_key(&id)
                    || self.promptless_runtime_starts.contains(&id)
                    || self.runtime_attach_pending.contains(&id)
            },
        ) else {
            self.show_warning_toast(tr!("models.restart_busy", provider = name));
            return;
        };
        // Prepare the whole batch before touching any healthy runtime.
        let requests = targets
            .into_iter()
            .map(|session| {
                let cwd = self
                    .workspace_path_for_session(session)
                    .ok_or_else(|| anyhow::anyhow!(tr!("errors.prepare_task_project_not_found")))?;
                let mut request = self.driver_start_request_for_session(session, cwd.to_owned())?;
                request.expected_runtime_id = self.runtimes.get(&session.id).map(|r| r.runtime_id);
                // A stopped turn may have intentionally parked follow-ups.
                // Only resume the queue if it was empty before the restart.
                Ok((request, session.queued_messages.is_empty()))
            })
            .collect::<anyhow::Result<Vec<_>>>();
        let requests = match requests {
            Ok(requests) => requests,
            Err(error) => {
                self.show_toast(tr!(
                    "models.restart_failed",
                    provider = name,
                    error = error.to_string()
                ));
                return;
            }
        };
        if requests.is_empty() {
            self.show_success_toast(tr!("models.restart_idle", provider = name));
            self.refresh_provider_model_discovery(provider);
            self.ensure_provider_inspection(provider, true, cx);
            return;
        }
        self.provider_actions
            .insert(provider, ProviderAction::Restart);
        for (request, _) in &requests {
            self.promptless_runtime_starts.insert(request.session_id);
            self.runtimes.remove(&request.session_id);
        }
        cx.spawn(async move |this, cx| {
            let mut failure = None;
            for (request, resume_queue) in requests {
                let id = request.session_id;
                if !this
                    .read_with(cx, |this, _| this.promptless_runtime_starts.contains(&id))
                    .unwrap_or(false)
                {
                    continue;
                }
                let options = request.options.clone();
                let cwd = options.cwd.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move { start_driver(request, cwd) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    let pending = this.promptless_runtime_starts.remove(&id);
                    let current = pending
                        && !this.runtimes.contains_key(&id)
                        && this
                            .state
                            .sessions
                            .iter()
                            .find(|s| s.id == id && s.provider == provider)
                            .and_then(|session| {
                                let cwd = this.workspace_path_for_session(session)?;
                                this.driver_start_request_for_session(session, cwd.to_owned())
                                    .ok()
                            })
                            .is_some_and(|request| request.options == options);
                    match result {
                        Ok(driver) if current => {
                            this.install_prepared_driver(id, driver);
                        }
                        Ok(driver) => {
                            driver.discard();
                            if pending {
                                failure.get_or_insert_with(|| tr!("models.restart_changed"));
                            }
                        }
                        Err(error) => {
                            failure.get_or_insert_with(|| error.to_string());
                        }
                    }
                    if pending {
                        if this.pending_goal_operations.contains_key(&id) {
                            this.start_goal_runtime(id, cx);
                        }
                        if resume_queue {
                            this.drain_queued_message(id, cx);
                        }
                    }
                    cx.notify();
                });
            }
            let _ = this.update(cx, |this, cx| {
                this.provider_actions.remove(&provider);
                if let Some(error) = failure {
                    this.show_toast(tr!("models.restart_failed", provider = name, error = error));
                } else {
                    this.show_success_toast(tr!("models.restarted", provider = name));
                }
                this.refresh_provider_model_discovery(provider);
                this.ensure_provider_inspection(provider, true, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Ask every installed CLI for its version, one short-lived subprocess per
    /// provider on its own thread. Answers land in `provider_versions` through
    /// the drain loop; render reads only that map.
    pub(super) fn request_provider_version_probes(&mut self) {
        let targets = self
            .probes
            .iter()
            .filter(|probe| probe.installed && !self.provider_actions.contains_key(&probe.provider))
            .map(|probe| probe.provider)
            .collect::<Vec<_>>();
        for provider in targets {
            if !self.provider_version_probes_pending.insert(provider) {
                continue;
            }
            let provider_version_tx = self.provider_version_tx.clone();
            let generation = self.provider_detection_generation;
            let event_wake = self.event_wake_tx.clone();
            let daemon = self.daemon.client();
            let binary_override = self.state.provider_binary_overrides.get(&provider).cloned();
            if std::thread::Builder::new()
                .name(format!("launcher-{}-version-probe", provider.id()))
                .spawn(move || {
                    let version = match daemon.request(
                        Uuid::nil(),
                        Uuid::nil(),
                        launcher_client::Command::ProbeProvider {
                            provider,
                            binary_override,
                            discover_models: false,
                            probe_version: true,
                        },
                    ) {
                        Ok(launcher_client::ResponsePayload::ProviderProbe { version, .. }) => {
                            version
                        }
                        _ => None,
                    };
                    if provider_version_tx
                        .send((daemon, generation, provider, version))
                        .is_ok()
                    {
                        signal_event_pump(&event_wake);
                    }
                })
                .is_err()
            {
                self.provider_version_probes_pending.remove(&provider);
            }
        }
    }

    pub(super) fn drain_provider_version_events(&mut self) -> bool {
        let mut changed = false;
        while let Ok((source, generation, provider, version)) =
            self.provider_version_events.try_recv()
        {
            if generation != self.provider_detection_generation
                || source.is_disconnected()
                || !source.same_connection(&self.daemon.client())
            {
                continue;
            }
            self.provider_version_probes_pending.remove(&provider);
            self.provider_versions.insert(provider, version);
            changed = true;
        }
        changed
    }

    /// Re-detect provider CLIs off-thread — every provider for the Providers
    /// page's refresh, or one whose binary override just changed. Also re-runs
    /// model discovery and version probes for whatever the detection finds
    /// installed.
    pub(super) fn refresh_provider_detection(&mut self, scope: Option<ProviderKind>) {
        // An edit can supersede a startup probe. Restart the whole pass if it
        // was still running so no provider is left waiting for the old pass.
        let scope = scope.filter(|_| self.provider_detection_remaining == 0);
        let mut providers = match scope {
            Some(provider) => vec![provider],
            None => ProviderKind::ALL.to_vec(),
        };
        // An installer can briefly unlink its executable. Only its final
        // verification should publish that path while it holds the update.
        providers.retain(|provider| {
            self.provider_actions.get(provider) != Some(&ProviderAction::UpdateClient)
        });
        if providers.is_empty() {
            return;
        }
        self.provider_detection_generation = self.provider_detection_generation.wrapping_add(1);
        let generation = self.provider_detection_generation;
        self.provider_version_probes_pending.clear();
        self.provider_detection_remaining = providers.len();
        let overrides = self.state.provider_binary_overrides.clone();
        let provider_detection_tx = self.provider_detection_tx.clone();
        let event_wake = self.event_wake_tx.clone();
        let detect_providers = providers.clone();
        let daemon = self.daemon.client();
        if std::thread::Builder::new()
            .name("launcher-provider-detection".into())
            .spawn(move || {
                for provider in detect_providers {
                    let response = daemon.request(
                        Uuid::nil(),
                        Uuid::nil(),
                        launcher_client::Command::ProbeProvider {
                            provider,
                            binary_override: overrides.get(&provider).cloned(),
                            discover_models: false,
                            probe_version: false,
                        },
                    );
                    let probe = match response {
                        Ok(launcher_client::ResponsePayload::ProviderProbe { probe, .. }) => probe,
                        _ => ProviderProbe {
                            provider,
                            installed: false,
                            instance_id: None,
                            catalog_source: None,
                            path: None,
                            models: crate::model_catalog::fallback_models(provider),
                            agent_presets: crate::model_catalog::fallback_agent_presets(provider),
                        },
                    };
                    if provider_detection_tx
                        .send((daemon.clone(), generation, probe))
                        .is_ok()
                    {
                        signal_event_pump(&event_wake);
                    }
                }
            })
            .is_err()
        {
            self.provider_detection_remaining = 0;
            return;
        }
        // A refresh means "re-check everything about these providers":
        // clearing the per-launch guard lets each one's catalog discovery run
        // again as its detection lands below.
        for provider in providers {
            self.provider_model_discoveries_pending.remove(&provider);
            self.provider_model_discoveries.remove(&provider);
        }
    }

    pub(super) fn drain_provider_detection_events(&mut self) -> bool {
        let mut changed = false;
        let mut installed_providers = Vec::new();
        while let Ok((source, generation, probe)) = self.provider_detection_events.try_recv() {
            if generation != self.provider_detection_generation
                || !source.same_connection(&self.daemon.client())
            {
                continue;
            }
            if source.is_disconnected() {
                self.provider_detection_remaining =
                    self.provider_detection_remaining.saturating_sub(1);
                continue;
            }
            let provider = probe.provider;
            let installed = probe.installed;
            self.provider_detection_remaining = self.provider_detection_remaining.saturating_sub(1);
            if self.provider_detection_remaining == 0 {
                self.provider_detection_checked_at = Some(Instant::now());
            }
            let changed_instance = self
                .provider_probe(provider)
                .is_some_and(|old| old.path != probe.path || old.instance_id != probe.instance_id);
            if changed_instance {
                self.reset_instance_quota(provider);
                self.provider_model_discoveries_pending.remove(&provider);
            }
            if let Some(existing) = self
                .probes
                .iter_mut()
                .find(|existing| existing.provider == provider)
            {
                if !changed_instance
                    && (self
                        .provider_model_discoveries_pending
                        .contains_key(&provider)
                        || self.provider_actions.contains_key(&provider))
                {
                    // A manual refresh may overlap an older live discovery.
                    // Keep that newer catalog while still accepting PATH
                    // detection from this response.
                    existing.installed = probe.installed;
                    existing.path = probe.path;
                } else {
                    self.provider_page.invalidate_models(provider);
                    *existing = probe;
                }
            } else {
                self.provider_page.invalidate_models(provider);
                self.probes.push(probe);
            }
            if installed {
                installed_providers.push(provider);
            } else {
                self.provider_versions.remove(&provider);
            }
            changed = true;
        }
        for provider in installed_providers {
            self.request_provider_model_discovery(provider);
        }
        if changed {
            self.request_provider_version_probes();
        }
        changed
    }

    /// Whether the provider can back a new session: installed and not switched
    /// off in the Providers settings.
    pub(super) fn provider_enabled(&self, provider: ProviderKind) -> bool {
        !self.state.disabled_providers.contains(&provider)
            && self
                .provider_probe(provider)
                .is_some_and(|probe| probe.installed)
    }

    /// Whether the model picker has no provider left to offer — nothing
    /// detected on this machine, or everything switched off — so the
    /// composer's trigger, the picker panel, and the send button all swap to
    /// their unavailable state.
    pub(super) fn model_picker_has_no_providers(&self) -> bool {
        let locked_provider = self
            .selected_session()
            .filter(|session| !session.messages.is_empty())
            .map(|session| session.provider);
        super::composer::picker_has_no_providers(
            &self.probes,
            &self.state.disabled_providers,
            locked_provider,
            self.provider_detection_checked_at.is_some(),
        )
    }

    pub(super) fn model_for_session<'a>(&'a self, session: &'a AgentSession) -> Option<&'a str> {
        session.model.as_deref().or_else(|| {
            self.provider_probe(session.provider)
                .and_then(ProviderProbe::preferred_model)
                .map(|model| model.id.as_str())
        })
    }

    pub(super) fn model_display_name(&self, provider: ProviderKind, model: Option<&str>) -> String {
        let Some(model) = model else {
            return provider.short_name().to_owned();
        };
        self.provider_probe(provider)
            .and_then(|probe| probe.model(model))
            .map(|candidate| candidate.name.clone())
            .unwrap_or_else(|| model.to_owned())
    }

    pub(super) fn model_metadata_for_session(
        &self,
        session: &AgentSession,
    ) -> Option<&ProviderModel> {
        let model = self.model_for_session(session)?;
        self.provider_probe(session.provider)?.model(model)
    }

    pub(super) fn catalog_model_id_for_session<'a>(
        &'a self,
        session: &'a AgentSession,
    ) -> Option<&'a str> {
        self.model_metadata_for_session(session)
            .map(|model| model.id.as_str())
            .or_else(|| self.model_for_session(session))
    }

    pub(super) fn selected_transcript_blocks(&self) -> &[TranscriptBlock] {
        self.selected_session()
            .map(|session| session.transcript_blocks.as_slice())
            .unwrap_or(&[])
    }

    pub(super) fn save(&mut self) {
        if self.state.update_workspace_flags() {
            self.save_with_daemon_settings();
            return;
        }
        self.save_state(None);
    }

    // A task or window save must never publish a stale copy of the
    // daemon's settings, especially before the first remote refresh.
    pub(super) fn save_with_daemon_settings(&mut self) {
        let error = self
            .daemon
            .update_settings(self.state.daemon_settings())
            .err();
        if error.is_some() {
            self.state.apply_daemon_settings(self.daemon.settings());
        }
        self.save_state(error);
    }

    fn save_state(&mut self, settings_error: Option<anyhow::Error>) {
        self.last_stream_save = Instant::now();
        let daemon_error = settings_error.map(|error| error.to_string());
        let app_error = self
            .store
            .save(&self.state)
            .err()
            .map(|error| error.to_string());
        if let Some(error) = &daemon_error {
            launcher_diagnostics::failure("settings.save_failed", error);
        }
        if let Some(error) = &app_error {
            launcher_diagnostics::failure("state.save_failed", error);
        }
        if let Some(error) = daemon_error.or(app_error) {
            self.show_toast(tr!("errors.save_local_state", error = error));
        } else {
            self.stream_state_dirty = false;
        }
    }

    // Keep provider and transcript forks together on the daemon when supported.
    fn history_authority(&self) -> Option<launcher_client::DaemonClient> {
        let client = self.daemon.client();
        client
            .daemon_info()
            .capabilities
            .iter()
            .any(|s| s == "sessionHeads")
            .then_some(client)
    }

    pub(super) fn fork_session_from_response(
        &mut self,
        session_id: Uuid,
        turn_count: usize,
        cx: &mut Context<Self>,
    ) {
        if self.response_fork_preparations.contains_key(&session_id)
            || self.promptless_runtime_starts.contains(&session_id)
            || self.submission_preparations.contains_key(&session_id)
        {
            self.show_toast(tr!("session.response_cannot_fork"));
            cx.notify();
            return;
        }
        let Some(source) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .cloned()
        else {
            self.show_toast(tr!("session.response_unavailable"));
            cx.notify();
            return;
        };
        if self.state.selected_session != Some(session_id)
            || !matches!(source.status, SessionStatus::Idle | SessionStatus::Failed)
            || !source.provider.supports_conversation_fork()
            || source
                .turns
                .get(turn_count.saturating_sub(1))
                .is_none_or(|turn| turn.turn_count != turn_count || !turn.provider_turn_started)
        {
            self.show_toast(tr!("session.response_cannot_fork"));
            cx.notify();
            return;
        }
        if let Some(client) = self.history_authority() {
            let provider = source.provider;
            let expected_tail_id = source.turns.last().map(|t| t.id);
            self.response_fork_preparations
                .insert(session_id, turn_count);
            self.hide_toast();
            cx.notify();
            cx.spawn(async move |launcher, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        match client.request(
                            session_id,
                            Uuid::nil(),
                            launcher_client::Command::ForkSessionFromResponse {
                                turn_count,
                                expected_tail_id,
                            },
                        ) {
                            Ok(launcher_client::ResponsePayload::SessionForked { session })
                                if session.id != session_id =>
                            {
                                Ok(PreparedResponseFork {
                                    committed: true,
                                    forked: session,
                                    prepared_driver: None,
                                })
                            }
                            Ok(_) => Err(tr!("session.response_unavailable")),
                            Err(e) => Err(e.to_string()),
                        }
                    })
                    .await;
                let _ = launcher.update(cx, move |launcher, cx| {
                    launcher.finish_response_fork(session_id, turn_count, provider, result, cx);
                });
            })
            .detach();
            return;
        }

        let Some(source_workspace_path) = self
            .workspace_path_for_session(&source)
            .map(std::path::Path::to_path_buf)
        else {
            self.show_toast(tr!("errors.task_project_not_found"));
            cx.notify();
            return;
        };

        let provider = source.provider;
        let project_id = source.project_id;
        let fork_title = next_response_fork_title(
            source.display_title(),
            self.state
                .sessions
                .iter()
                .filter(|session| session.project_id == project_id)
                .map(AgentSession::display_title),
        );
        let provider_turn_count = source
            .turns
            .iter()
            .take(turn_count)
            .filter(|turn| turn.provider_turn_started)
            .count();
        let turns_to_remove = source.provider_turns_after(turn_count);
        let driver = self
            .runtimes
            .get(&session_id)
            .map(|runtime| runtime.driver.clone());
        let binary_provider = match provider {
            ProviderKind::Amp => Some("Amp"),
            ProviderKind::OpenCode => Some("OpenCode"),
            ProviderKind::Grok => Some("Grok Build"),
            _ => None,
        };
        let binary = binary_provider.and_then(|_| {
            self.probes
                .iter()
                .find(|probe| probe.provider == provider)
                .and_then(|probe| probe.path.clone())
        });
        if let Some(provider_name) = binary_provider
            && binary.is_none()
        {
            self.show_toast(tr!(
                "errors.provider_not_installed",
                provider = provider_name
            ));
            cx.notify();
            return;
        }
        let driver_start = if matches!(
            provider,
            ProviderKind::Codex | ProviderKind::DeepSeek | ProviderKind::OhMyPi | ProviderKind::Pi
        ) && driver.is_none()
        {
            match self.driver_start_request_for_session(&source, source_workspace_path.clone()) {
                Ok(request) => Some(request),
                Err(error) => {
                    self.show_toast(tr!("errors.fork_task", error = error));
                    cx.notify();
                    return;
                }
            }
        } else {
            None
        };
        let request = ResponseForkRequest {
            workspace_client: launcher_client::WorkspaceClient::supervised(&self.daemon),
            source,
            source_workspace_path,
            fork_title,
            turn_count,
            provider_turn_count,
            turns_to_remove,
            binary,
            driver,
            driver_start,
        };

        self.response_fork_preparations
            .insert(session_id, turn_count);
        self.hide_toast();
        cx.notify();

        cx.spawn(async move |launcher, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { perform_response_fork(request) })
                .await;
            let _ = launcher.update(cx, move |launcher, cx| {
                launcher.finish_response_fork(session_id, turn_count, provider, result, cx);
            });
        })
        .detach();
    }

    fn finish_response_fork(
        &mut self,
        session_id: Uuid,
        turn_count: usize,
        provider: ProviderKind,
        result: Result<PreparedResponseFork, String>,
        cx: &mut Context<Self>,
    ) {
        if self.response_fork_preparations.get(&session_id) != Some(&turn_count) {
            return;
        }
        self.response_fork_preparations.remove(&session_id);

        let PreparedResponseFork {
            committed,
            forked,
            prepared_driver,
        } = match result {
            Ok(prepared) => prepared,
            Err(error) => {
                if matches!(provider, ProviderKind::Pi | ProviderKind::OhMyPi) {
                    // A failed restore after one of these creates a fork can
                    // leave the resident RPC process on that fork. Recreate it
                    // lazily from the source cursor on its next prompt.
                    if let Some(runtime) = self.runtimes.remove(&session_id) {
                        runtime.driver.close();
                    }
                }
                self.drain_queued_message(session_id, cx);
                self.show_toast(error);
                cx.notify();
                return;
            }
        };

        if let Some(prepared) = prepared_driver
            && !self.runtimes.contains_key(&session_id)
        {
            self.install_prepared_driver(session_id, prepared);
        }

        let fork_id = forked.id;
        if committed {
            // A catalog refresh may already have installed this daemon ID.
            if let Some(old) = self.state.sessions.iter_mut().find(|s| s.id == fork_id) {
                if !old.detail_loaded {
                    *old = forked;
                }
            } else {
                self.state.sessions.push(forked);
            }
        } else {
            self.state.push_session(forked);
        }
        self.select_session(fork_id, cx);
        self.drain_queued_message(session_id, cx);
        self.show_success_toast(tr!("session.forked_from_response"));
        cx.notify();
    }

    /// Resolves the turn options a driver should run with, dropping a reasoning
    /// effort or service tier the resolved model does not offer. Driver start
    /// and in-session option changes both go through this so they cannot
    /// disagree about what the session is currently set to.
    pub(super) fn session_options(&self, session: &AgentSession) -> SessionOptions {
        let model = session.model.clone().or_else(|| {
            self.provider_probe(session.provider)
                .and_then(ProviderProbe::preferred_model)
                .map(|model| model.id.clone())
        });
        let model_metadata = self.model_metadata_for_session(session);
        let mut reasoning_effort = session.reasoning_effort.clone().filter(|effort| {
            model_metadata.is_some_and(|model| {
                model
                    .reasoning_efforts
                    .iter()
                    .any(|option| option.id == *effort)
            })
        });
        let mut service_tier = session.service_tier.clone().filter(|tier| {
            tier == "default"
                || model_metadata.is_some_and(|model| {
                    model.service_tiers.iter().any(|option| option.id == *tier)
                })
        });
        let context_window = session.context_window.clone().filter(|window| {
            model_metadata.is_some_and(|model| {
                model
                    .context_windows
                    .iter()
                    .any(|option| option.id == *window)
            })
        });
        if session.provider == ProviderKind::Cursor
            && let Some(requested) = model.as_deref()
            && let Some(probe) = self.provider_probe(session.provider)
            && let Some(matched) =
                launcher_protocol::model_catalog::cursor_catalog_model(&probe.models, requested)
        {
            if reasoning_effort.is_none() {
                reasoning_effort = launcher_protocol::model_catalog::cursor_suffix_reasoning_effort(
                    &matched.suffix,
                    &matched.model.reasoning_efforts,
                );
            }
            if service_tier.is_none() {
                service_tier = launcher_protocol::model_catalog::cursor_suffix_service_tier(
                    &matched.suffix,
                    &matched.model.service_tiers,
                );
            }
        }
        SessionOptions {
            mode: session.runtime_mode,
            model,
            reasoning_effort,
            service_tier,
            context_window,
        }
    }

    pub(super) fn agent_preset_for_session(&self, session: &AgentSession) -> Option<String> {
        if session.provider != ProviderKind::DeepSeek {
            return None;
        }
        session.agent_preset.clone().or_else(|| {
            self.provider_probe(session.provider)
                .and_then(ProviderProbe::preferred_agent_preset)
                .map(|preset| preset.id.clone())
        })
    }

    pub(super) fn agent_preset_label_for_session(&self, session: &AgentSession) -> Option<String> {
        let id = self.agent_preset_for_session(session)?;
        Some(
            self.provider_probe(session.provider)
                .and_then(|probe| probe.agent_presets.iter().find(|preset| preset.id == id))
                .map(|preset| preset.display_name())
                .unwrap_or(id),
        )
    }

    /// Releases provider processes for sessions nobody has touched in a while.
    ///
    /// Codex, Pi and Oh My Pi keep a process resident between turns, so an abandoned task
    /// otherwise holds an agent — and, with Computer Use on, a whole process
    /// tree — for as long as the app runs. Recreating a runtime is exactly the
    /// work the next prompt already does after Stop, and the resume cursor is
    /// persisted, so the conversation survives.
    pub(super) fn reap_idle_sessions(&mut self) {
        if self.last_idle_session_sweep.elapsed() < IDLE_SESSION_SWEEP_INTERVAL {
            return;
        }
        self.last_idle_session_sweep = Instant::now();
        let idle = self
            .runtimes
            .iter()
            .filter(|(session_id, runtime)| {
                let session = self
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == **session_id);
                !runtime.driver.authoritative_stream()
                    && session_is_reapable(
                        session,
                        runtime.last_active_at.elapsed(),
                        self.session_has_live_background_work(**session_id),
                    )
            })
            .map(|(session_id, _)| *session_id)
            .collect::<Vec<_>>();
        for session_id in idle {
            // Idle reaping is an explicit daemon-runtime release. Merely
            // dropping a client attachment must not stop work observed by a
            // second desktop or browser client.
            if let Some(runtime) = self.runtimes.remove(&session_id) {
                runtime.driver.close();
            }
        }
    }

    /// Applies a changed model, effort, tier, or mode to a session. Transports
    /// that carry these per turn absorb the change and keep running; the rest
    /// are torn down so the next prompt starts with the new options.
    pub(super) fn apply_session_options(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        let Some(options) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(|session| self.session_options(session))
        else {
            return;
        };
        let Some(runtime) = self.runtimes.get_mut(&session_id) else {
            return;
        };
        if runtime
            .effective_access
            .is_some_and(|(requested, _)| requested != options.mode)
        {
            runtime.effective_access = None;
        }
        runtime.options_generation = runtime.options_generation.wrapping_add(1);
        if runtime.options_pending || runtime.restart_when_idle {
            return;
        }
        let rid = runtime.runtime_id;
        runtime.options_pending = true;
        let generation = runtime.options_generation;
        let driver = runtime.driver.clone();
        cx.spawn(async move |launcher, cx| {
            let applied = cx
                .background_executor()
                .spawn(async move { driver.apply_options(options) })
                .await;
            let _ = launcher.update(cx, |launcher, cx| {
                let Some(runtime) = launcher
                    .runtimes
                    .get_mut(&session_id)
                    .filter(|r| r.runtime_id == rid)
                else {
                    return;
                };
                runtime.options_pending = false;
                if !applied {
                    if launcher
                        .state
                        .sessions
                        .iter()
                        .any(|s| s.id == session_id && s.is_busy())
                    {
                        runtime.restart_when_idle = true;
                        return;
                    }
                    launcher.reset_session_runtime(session_id);
                } else if runtime.options_generation != generation {
                    launcher.apply_session_options(session_id, cx);
                    return;
                }
                launcher.drain_queued_message(session_id, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn driver_start_request_for_session(
        &self,
        session: &AgentSession,
        cwd: PathBuf,
    ) -> anyhow::Result<DriverStartRequest> {
        let binary = if self
            .daemon
            .client()
            .daemon_info()
            .capabilities
            .iter()
            .any(|cap| cap == "daemonRuntime")
        {
            PathBuf::new()
        } else {
            self.probes
                .iter()
                .find(|probe| probe.provider == session.provider)
                .and_then(|probe| probe.path.clone())
                .ok_or_else(|| {
                    anyhow::anyhow!(tr!(
                        "errors.provider_not_found",
                        provider = session.provider.display_name()
                    ))
                })?
        };
        let agent_preset = self.agent_preset_for_session(session);
        let SessionOptions {
            mode,
            model,
            reasoning_effort,
            service_tier,
            context_window,
        } = self.session_options(&session);
        Ok(DriverStartRequest {
            session_id: session.id,
            project_id: session.project_id,
            expected_runtime_id: None,
            provider: session.provider,
            options: DriverStartOptions {
                binary,
                cwd,
                mode,
                model,
                reasoning_effort,
                service_tier,
                context_window,
                agent_preset,
                computer_use_enabled: self.state.computer_use_enabled,
                provider_cursor: session.provider_cursor.clone(),
            },
            event_wake: self.event_wake_tx.clone(),
            daemon: self.daemon.clone(),
        })
    }

    /// Start the session's provider runtime for a goal operation, without a
    /// prompt or a turn. Goals live on the provider thread itself, so this
    /// mirrors the Codex CLI, whose thread starts at launch: prepare the
    /// workspace, spawn the provider, and let the queued goal operations
    /// drain once the runtime installs. The session stays `Idle` throughout —
    /// no turn begins and nothing lands in the transcript.
    pub(super) fn start_goal_runtime(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        if self.runtimes.contains_key(&session_id)
            || self.promptless_runtime_starts.contains(&session_id)
            || self.submission_preparations.contains_key(&session_id)
        {
            // An installed or installing runtime picks the queue up when the
            // install path drains pending goal operations.
            return;
        }
        let Some(session) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
        else {
            self.pending_goal_operations.remove(&session_id);
            return;
        };
        let project_id = session.project_id;
        let provisional_cwd = self
            .workspace_path_for_session(session)
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let driver_start = self.driver_start_request_for_session(session, provisional_cwd);
        let Some(project) = self
            .state
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .cloned()
        else {
            self.pending_goal_operations.remove(&session_id);
            self.show_toast(tr!("errors.prepare_task_project_not_found"));
            cx.notify();
            return;
        };
        let plan = self.workspace_for_submission(session, &project);
        // A fresh worktree task names its branch after the first prompt; when
        // the goal arrives first, the objective is that intent.
        let naming_prompt = self
            .pending_goal_operations
            .get(&session_id)
            .into_iter()
            .flatten()
            .rev()
            .find_map(|operation| match operation {
                crate::model::GoalOperation::Set {
                    objective: Some(objective),
                    ..
                } => Some(objective.clone()),
                _ => None,
            })
            .unwrap_or_else(|| tr!("goal.title"));
        self.promptless_runtime_starts.insert(session_id);
        cx.notify();
        let workspace_client = launcher_client::WorkspaceClient::supervised(&self.daemon);
        cx.spawn(async move |launcher, cx| {
            let prepared = cx
                .background_executor()
                .spawn(async move {
                    prepare_submission(
                        workspace_client,
                        project,
                        plan,
                        Some(driver_start),
                        session_id,
                        &naming_prompt,
                    )
                })
                .await;
            let _ = launcher.update(cx, move |launcher, cx| {
                launcher.finish_goal_runtime_start(session_id, prepared, cx);
            });
        })
        .detach();
    }

    /// Worktree materialization and process launch can outlive a settings
    /// edit. Reuse the completed workspace, but never send the first prompt
    /// or goal through a process that started with the old access mode.
    fn refresh_prepared_launch(
        &mut self,
        session_id: Uuid,
        prepared: &mut PreparedSubmission,
        submission: Option<&ComposerSubmission>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((provider, started)) = prepared.started_with.as_ref() else {
            return false;
        };
        if !matches!(prepared.driver, Some(Ok(_))) || self.runtimes.contains_key(&session_id) {
            return false;
        }
        let Some(session) = self.state.sessions.iter().find(|s| s.id == session_id) else {
            return false;
        };
        let cwd = started.cwd.clone();
        let mut request = self.driver_start_request_for_session(session, cwd.clone());
        if request.as_ref().is_ok_and(|next| {
            launch_still_matches((*provider, started), (next.provider, &next.options))
        }) {
            return false;
        }
        if let Some(Ok(old)) = prepared.driver.take() {
            if old.handle.daemon_runtime()
                && let Ok(next) = &mut request
            {
                next.expected_runtime_id = Some(old.runtime_id);
            }
            old.discard();
        }
        let workspace = prepared.workspace.clone();
        let submission = submission.cloned();
        if submission.is_none() {
            self.promptless_runtime_starts.insert(session_id);
        }
        cx.spawn(async move |launcher, cx| {
            let prepared = cx
                .background_executor()
                .spawn(async move { launch_in_workspace(workspace, cwd, Some(request)) })
                .await;
            let _ = launcher.update(cx, |launcher, cx| {
                if let Some(submission) = submission {
                    launcher.finish_submission_preparation(
                        session_id,
                        submission,
                        Ok(prepared),
                        cx,
                    );
                } else {
                    launcher.finish_goal_runtime_start(session_id, Ok(prepared), cx);
                }
            });
        })
        .detach();
        true
    }

    fn finish_goal_runtime_start(
        &mut self,
        session_id: Uuid,
        prepared: anyhow::Result<PreparedSubmission>,
        cx: &mut Context<Self>,
    ) {
        if !self.promptless_runtime_starts.remove(&session_id) {
            return;
        }
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                self.record_preparation_failure(session_id, "goal_workspace", &error);
                // The goal is lost but nothing else is: messages queued
                // behind this start resubmit through the ordinary path,
                // which starts its own runtime.
                self.pending_goal_operations.remove(&session_id);
                self.unwind_unconfirmed_pursuit_turn(session_id);
                self.show_toast(error.to_string());
                self.drain_queued_message(session_id, cx);
                cx.notify();
                return;
            }
        };
        let mut prepared = prepared;
        if self.refresh_prepared_launch(session_id, &mut prepared, None, cx) {
            return;
        }
        let PreparedSubmission {
            workspace, driver, ..
        } = prepared;
        if !self
            .state
            .sessions
            .iter()
            .any(|session| session.id == session_id)
        {
            // The task was removed while its provider was starting.
            self.pending_goal_operations.remove(&session_id);
            if let Some(Ok(prepared)) = driver {
                prepared.discard();
            }
            return;
        }
        let workspace_changed = self.state.session_mut(session_id).is_some_and(|session| {
            let changed = session.workspace != workspace;
            session.workspace = workspace;
            changed
        });
        if workspace_changed && self.state.selected_session == Some(session_id) {
            self.invalidate_workspace_queries(cx);
            self.reload_clean_right_panel_file_editors(cx);
            self.ensure_right_panel_terminals(cx);
        }
        match driver {
            Some(Ok(prepared)) => {
                if self.runtimes.contains_key(&session_id) {
                    // Another path installed a runtime meanwhile; that thread
                    // is the session's, so the goal routes there instead.
                    prepared.discard();
                    self.drain_pending_goal_operations(session_id);
                } else {
                    // Install drains the pending operations itself.
                    self.install_prepared_driver(session_id, prepared);
                }
            }
            None => self.drain_pending_goal_operations(session_id),
            Some(Err(error)) => {
                self.record_preparation_failure(session_id, "goal_driver", &error);
                self.pending_goal_operations.remove(&session_id);
                self.unwind_unconfirmed_pursuit_turn(session_id);
                self.show_toast(error.to_string());
                self.drain_queued_message(session_id, cx);
                cx.notify();
                return;
            }
        }
        self.save();
        self.drain_queued_message(session_id, cx);
        cx.notify();
    }

    fn install_prepared_driver(
        &mut self,
        session_id: Uuid,
        prepared: PreparedDriver,
    ) -> DriverHandle {
        let handle = prepared.handle.clone();
        self.runtimes.insert(
            session_id,
            SessionRuntime {
                runtime_id: prepared.runtime_id,
                awaiting_text: None,
                controls_changed_at: Instant::now(),
                driver: prepared.handle,
                options_generation: 0,
                options_pending: false,
                restart_when_idle: false,
                effective_access: None,
                events: prepared.events,
                pending_events: VecDeque::new(),
                pending_steers: VecDeque::new(),
                stream_phase: None,
                park_announced: false,
                stream_remeasure_pending: false,
                pending_permission: None,
                pending_user_input: None,
                computer_use_previews: Vec::new(),
                last_driver_error: None,
                last_active_at: Instant::now(),
                last_background_refresh_at: Instant::now()
                    .checked_sub(BACKGROUND_WORK_REFRESH_INTERVAL)
                    .unwrap_or_else(Instant::now),
            },
        );
        // Startup can emit before the background task hands this receiver to
        // the runtime map. Wake once after installation so those buffered
        // events cannot be stranded behind an already-consumed edge.
        signal_event_pump(&self.event_wake_tx);
        // Goal operations accepted while no runtime existed ride the first
        // install, whichever path performed it. The driver applies them once
        // its thread opens, before any queued prompt.
        self.drain_pending_goal_operations(session_id);
        handle
    }

    pub(super) fn submit_composer_submission(
        &mut self,
        submission: ComposerSubmission,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.selected_session() else {
            return;
        };
        if self.response_fork_preparations.contains_key(&session.id) {
            return;
        }
        if session.status == SessionStatus::Background {
            // The turn is parked on detached work and the provider is idle,
            // so the message goes straight in as a steer: queued, it would
            // wait for a settle that only the message itself could hasten.
            self.steer_composer_submission(submission, cx);
            return;
        }
        let session_id = session.id;
        if session.is_busy() || self.defer_until_events_drained(session_id) {
            // While the agent is working, Enter queues a follow-up instead of
            // refusing the message. The queue drains once the turn settles.
            self.enqueue_follow_up_submission(session_id, submission, cx);
            return;
        }
        self.submit_submission_for_session(session_id, submission, cx);
    }

    /// Deliver a steering message into the running turn. Providers without a
    /// live-turn transport (or a session that is not actively working) fall
    /// back to queueing a follow-up.
    pub(super) fn steer_composer_submission(
        &mut self,
        submission: ComposerSubmission,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.selected_session() else {
            return;
        };
        if !session.is_busy() {
            self.submit_composer_submission(submission, cx);
            return;
        }
        // A turn that has not reached the provider yet cannot be steered; the
        // driver reports the outcome asynchronously via SteerAccepted or
        // SteerRejected once it is handed off.
        if !self.session_can_steer(session) {
            self.enqueue_follow_up_submission(session.id, submission, cx);
            return;
        }
        let mut submission = submission;
        if submission.queued_message_id.is_none() {
            submission
                .resolve_once(self.resolve_skill_submission(session.provider, &submission.prompt));
        }
        let session_id = session.id;
        let turn_id = session.active_turn_id();
        let options = self.session_options(session);
        let queued = submission.into_queued_message();
        let id = queued.id;
        let retained = session.queued_messages.iter().any(|row| row.id == id);
        let Some(runtime) = self.runtimes.get_mut(&session_id) else {
            if !retained {
                self.enqueue_follow_up_submission(
                    session_id,
                    ComposerSubmission::from_queued_message(queued),
                    cx,
                );
            }
            return;
        };
        let runtime_id = runtime.runtime_id;
        let reply = match dispatch_steer(&mut runtime.pending_steers, queued, |message| {
            runtime.driver.steer(turn_id, message, options)
        }) {
            Ok(Some(reply)) => reply,
            Ok(None) => return,
            Err((error, draft)) => {
                let mut event =
                    Diagnostic::scoped("desktop.steer_enqueue_failed", session_id, runtime_id);
                event.turn = turn_id;
                event.classify_error_only(error.root_cause());
                event.error();
                // Nothing reached the daemon. An existing queue row is intact.
                if !retained {
                    self.restore_paused_submission(session_id, *draft, cx);
                }
                self.show_warning_toast(error.to_string());
                cx.notify();
                return;
            }
        };
        cx.spawn(async move |launcher, cx| {
            let Err(error) = reply.await else { return };
            let mut event =
                Diagnostic::scoped("desktop.steer_reply_failed", session_id, runtime_id);
            event.turn = turn_id;
            event.classify_error_only(error.root_cause());
            event.warn();
            let _ = launcher.update(cx, |this, cx| {
                let Some(runtime) = this
                    .runtimes
                    .get_mut(&session_id)
                    .filter(|r| r.runtime_id == runtime_id)
                else {
                    return;
                };
                let Some(session) = this.state.sessions.iter().find(|s| s.id == session_id) else {
                    return;
                };
                if retained && session.queued_messages.iter().any(|row| row.id == id) {
                    // A rejected settings check leaves the row in place.
                    // Unlock that same ID for an explicit user retry.
                    let Some(index) = runtime
                        .pending_steers
                        .iter()
                        .position(|s| s.queued_message_id == Some(id))
                    else {
                        return;
                    };
                    runtime.pending_steers.remove(index);
                } else if let Some(draft) =
                    unconfirmed_steer_draft(session, &runtime.pending_steers, id)
                {
                    // Preserve an editable copy. A late receipt still owns
                    // the original ID, and no automatic retry is safe here.
                    this.restore_paused_submission(session_id, draft, cx);
                } else {
                    return;
                }
                this.show_warning_toast(tr!("session.steer_unknown", message = error.to_string()));
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn session_can_steer(&self, session: &AgentSession) -> bool {
        session_has_active_provider_turn(session)
            && self.runtimes.get(&session.id).is_some_and(|runtime| {
                !runtime.options_pending
                    && !runtime.restart_when_idle
                    && runtime.driver.supports_steer()
            })
    }

    /// Resolve presentation-preserving composer syntax immediately before a
    /// prompt crosses into a provider transport.
    fn resolve_provider_submission(&self, provider: ProviderKind, prompt: &str) -> String {
        crate::composer_complete::resolved_submission(provider, prompt, &self.slash_command_index)
            .unwrap_or_else(|| prompt.to_owned())
    }

    /// Resolve only provider-native skill syntax for a live steering message.
    fn resolve_skill_submission(&self, provider: ProviderKind, prompt: &str) -> String {
        crate::composer_complete::resolved_skill_submission(
            provider,
            prompt,
            &self.slash_command_index,
        )
        .unwrap_or_else(|| prompt.to_owned())
    }

    pub(super) fn enqueue_follow_up_submission(
        &mut self,
        session_id: Uuid,
        mut submission: ComposerSubmission,
        cx: &mut Context<Self>,
    ) {
        if !submission.attachments.iter().any(|item| item.tag.is_some()) {
            submission.prompt = submission.prompt.trim().to_owned();
        }
        if submission.prompt.is_empty() {
            return;
        }
        if submission.queued_message_id.is_none()
            && let Some(session) = self.selected_session().filter(|s| s.id == session_id)
        {
            submission.resolve_once(
                self.resolve_provider_submission(session.provider, &submission.prompt),
            );
        }
        if let Some(session) = self.state.session_mut(session_id) {
            session
                .queued_messages
                .push(submission.into_queued_message());
            let mut event = Diagnostic::scoped("desktop.prompt_queued", session_id, Uuid::nil());
            event.provider = Some(session.provider.id());
            event.turn = session.active_turn_id();
            event.count = Some(session.queued_messages.len());
            event.emit();
            session.updated_at = unix_time();
        }
        self.save();
        cx.notify();
    }

    pub(super) fn remove_queued_message(
        &mut self,
        session_id: Uuid,
        message_id: Uuid,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.state.session_mut(session_id) {
            session
                .queued_messages
                .retain(|message| message.id != message_id);
            session.updated_at = unix_time();
        }
        self.save();
        cx.notify();
    }

    /// Pop a queued message back into the composer so the user can edit and
    /// resubmit it.
    pub(super) fn edit_queued_message(
        &mut self,
        session_id: Uuid,
        message_id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.selected_session != Some(session_id) {
            return;
        }
        // Check before removing the message so both drafts remain available.
        if !self.composer.read(cx).content(cx).is_empty() {
            self.show_warning_toast(tr!("composer.finish_draft_before_edit"));
            cx.notify();
            return;
        }
        let Some(message) = self.state.session_mut(session_id).and_then(|session| {
            let index = session
                .queued_messages
                .iter()
                .position(|message| message.id == message_id)?;
            session.updated_at = unix_time();
            Some(session.queued_messages.remove(index))
        }) else {
            return;
        };
        self.restore_composer_submission(ComposerSubmission::from_queued_message(message), cx);
        let focus_handle = self.composer_focus(cx);
        window.focus(&focus_handle, cx);
        self.save();
        cx.notify();
    }

    /// Deliver a queued follow-up into the running turn right away instead of
    /// waiting for the turn to settle. Falls through the same paths as a
    /// composer steer: an idle session starts a fresh turn, an unsteerable
    /// one re-queues the message.
    pub(super) fn steer_queued_message(
        &mut self,
        session_id: Uuid,
        message_id: Uuid,
        cx: &mut Context<Self>,
    ) {
        if self.state.selected_session != Some(session_id) {
            return;
        }
        let authoritative = self
            .selected_session()
            .is_some_and(|session| self.session_can_steer(session))
            && self
                .runtimes
                .get(&session_id)
                .is_some_and(|r| r.driver.authoritative_stream());
        let Some(message) = self.state.session_mut(session_id).and_then(|session| {
            let index = session
                .queued_messages
                .iter()
                .position(|message| message.id == message_id)?;
            if authoritative {
                // Pending moves this ID out of the queue atomically. A save
                // before that point would permanently retire the queue ID.
                return Some(session.queued_messages[index].clone());
            }
            session.updated_at = unix_time();
            Some(session.queued_messages.remove(index))
        }) else {
            return;
        };
        if !authoritative {
            self.save();
        }
        self.steer_composer_submission(ComposerSubmission::from_queued_message(message), cx);
    }

    /// Activate the same action as the oldest queued row's Steer control.
    /// When that control is unavailable, leave the queue untouched rather
    /// than removing and re-queueing its first message at the back.
    pub(super) fn steer_oldest_queued_message(&mut self, cx: &mut Context<Self>) {
        let Some((session_id, message_id)) = self.selected_session().and_then(|session| {
            if !self.session_can_steer(session) {
                return None;
            }
            Some((session.id, session.queued_messages.first()?.id))
        }) else {
            return;
        };
        self.steer_queued_message(session_id, message_id, cx);
    }

    fn defer_queue_drain(&mut self, session_id: Uuid) {
        if !self.pending_queue_drains.contains(&session_id) {
            self.pending_queue_drains.push(session_id);
        }
    }

    // The frame budget can expire immediately after TurnFinished. Handle
    // buffered steer replies, remote prompts and process exits in order
    // before reusing that runtime. The event pump schedules the next batch.
    fn defer_until_events_drained(&mut self, session_id: Uuid) -> bool {
        if self
            .runtimes
            .get(&session_id)
            .is_some_and(|runtime| has_buffered_turn_events(&runtime.pending_events))
        {
            self.defer_queue_drain(session_id);
            return true;
        }
        false
    }

    /// Start the next queued follow-up as a fresh turn. Only called once a
    /// settled turn has been fully closed, so the session is Idle.
    fn drain_queued_message(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        if self.response_fork_preparations.contains_key(&session_id) {
            return;
        }
        let Some(session) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
        else {
            return;
        };
        if session.is_busy()
            || session.queued_messages.is_empty()
            || self.runtimes.get(&session_id).is_some_and(|r|r.options_pending)
            // Messages parked behind a promptless provider start stay
            // queued until that runtime installs.
            || self.promptless_runtime_starts.contains(&session_id)
            || self.defer_until_events_drained(session_id)
        {
            return;
        }
        let Some(message) = self
            .state
            .session_mut(session_id)
            .map(|session| session.queued_messages.remove(0))
        else {
            return;
        };
        self.submit_submission_for_session(
            session_id,
            ComposerSubmission::from_queued_message(message),
            cx,
        );
    }

    fn submit_submission_for_session(
        &mut self,
        session_id: Uuid,
        submission: ComposerSubmission,
        cx: &mut Context<Self>,
    ) {
        if self.response_fork_preparations.contains_key(&session_id) {
            return;
        }
        let selected = self.state.selected_session == Some(session_id);
        let Some(session) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
        else {
            return;
        };
        if !session
            .provider
            .access_modes()
            .contains(&session.runtime_mode)
        {
            let mode = session.runtime_mode.label();
            let mut event = Diagnostic::scoped("desktop.prompt_blocked", session_id, Uuid::nil());
            event.provider = Some(session.provider.id());
            event.cause = Some("invalid_access_mode");
            event.warn();
            self.restore_paused_submission(session_id, submission, cx);
            self.show_warning_toast(tr!("commands.invalid_mode", value = mode));
            cx.notify();
            return;
        }
        if self
            .runtimes
            .get(&session_id)
            .is_some_and(|r| r.options_pending)
        {
            self.enqueue_follow_up_submission(session_id, submission, cx);
            return;
        }
        // A goal or restart already owns this session's next runtime.
        if self.promptless_runtime_starts.contains(&session_id) {
            self.enqueue_follow_up_submission(session_id, submission, cx);
            self.defer_queue_drain(session_id);
            return;
        }
        if session.status.is_busy() {
            self.enqueue_follow_up_submission(session_id, submission, cx);
            return;
        }
        // Capture composer expansion while the submitting workspace still
        // owns the command index. Background preparation may outlive a switch.
        let mut submission = submission;
        if selected && submission.queued_message_id.is_none() {
            submission.resolve_once(
                self.resolve_provider_submission(session.provider, &submission.prompt),
            );
        }
        let prompt = submission.prompt.clone();
        let human_prompt = submission.human_prompt();
        let project_id = session.project_id;
        let driver_start = (!self.runtimes.contains_key(&session_id)).then(|| {
            let provisional_cwd = self
                .workspace_path_for_session(session)
                .map(std::path::Path::to_path_buf)
                .unwrap_or_default();
            self.driver_start_request_for_session(session, provisional_cwd)
        });
        let Some(project) = self
            .state
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .cloned()
        else {
            let mut event = Diagnostic::scoped("desktop.prompt_blocked", session_id, Uuid::nil());
            event.provider = Some(session.provider.id());
            event.cause = Some("project_not_found");
            event.error();
            self.restore_paused_submission(session_id, submission, cx);
            self.show_toast(tr!("errors.prepare_task_project_not_found"));
            cx.notify();
            return;
        };
        let plan = self.workspace_for_submission(session, &project);
        // Publish the prompt immediately, even if a new worktree or provider
        // still needs to start. A worktree failure restores the draft.
        if selected {
            self.sync_transcript_rows();
        }
        let previous_kinds = if selected {
            self.transcript_row_kinds.borrow().clone()
        } else {
            Vec::new()
        };
        let transcript_anchor = if let Some(session) = self.state.session_mut(session_id) {
            session.set_title_from_prompt(&human_prompt);
            let turn_id = session.begin_turn_with_presentation(
                &prompt,
                submission.display_content.clone(),
                submission.attachments.clone(),
            );
            // Concurrent clients may observe the same settled turn. Carry
            // the queue identity through the prompt for daemon deduplication.
            if let Some(id) = submission.queued_message_id
                && let Some(message) = session.messages.last_mut()
            {
                message.id = id;
            }
            session.status = SessionStatus::Connecting;
            session.updated_at = unix_time();
            let mut event = Diagnostic::scoped("desktop.prompt_accepted", session_id, Uuid::nil());
            event.turn = Some(turn_id);
            event.provider = Some(session.provider.id());
            event.source = Some(if submission.queued_message_id.is_some() {
                "queue"
            } else {
                "composer"
            });
            event.emit();
            selected.then_some(TranscriptAnchor {
                session_id,
                turn_id,
            })
        } else {
            None
        };
        self.clear_session_unread(session_id);
        self.submission_preparations
            .insert(session_id, submission.clone());
        motion::note_task_progress(cx);
        if selected {
            self.activities_expanded.clear();
            self.clear_expanded_activities();
            self.expanded_turns.clear();
            self.transcript_control_focuses.borrow_mut().clear();
            self.hide_toast();
            self.transcript_anchor.set(transcript_anchor);
            // Provisional reservation: the anchored list has no measured
            // bounds until its first paint, and a zero end space cannot hold
            // the sent row at the viewport top — without scroll room past the
            // tail, the list clamps to its end and the prompt paints a frame
            // at the bottom before the first measured frame lifts it. Seed a
            // full viewport of end space instead; the overshoot is invisible
            // under the top anchor and the first measured frame trues it up.
            let mut provisional = self.transcript_rows.viewport_bounds().size.height;
            if provisional <= Pixels::ZERO {
                provisional = self.anchored_transcript_rows.viewport_bounds().size.height;
            }
            self.transcript_anchor_end_space.set(provisional);
            self.transcript_anchor_following.set(true);
            self.splice_transcript_rows_after_visibility_change(&previous_kinds);
            self.scroll_transcript_to_anchor();
        }
        cx.notify();

        // A running provider in an existing workspace needs no background preparation.
        if driver_start.is_none() && !matches!(plan.workspace, SessionWorkspace::NewWorktree { .. })
        {
            self.finish_submission_preparation(
                session_id,
                submission,
                Ok(PreparedSubmission {
                    workspace: plan.workspace,
                    started_with: None,
                    driver: None,
                }),
                cx,
            );
            return;
        }
        let workspace_client = launcher_client::WorkspaceClient::supervised(&self.daemon);
        cx.spawn(async move |launcher, cx| {
            let prepared = cx
                .background_executor()
                .spawn(async move {
                    prepare_submission(
                        workspace_client,
                        project,
                        plan,
                        driver_start,
                        session_id,
                        &human_prompt,
                    )
                })
                .await;
            let _ = launcher.update(cx, move |launcher, cx| {
                launcher.finish_submission_preparation(session_id, submission, prepared, cx);
            });
        })
        .detach();
    }

    fn finish_submission_preparation(
        &mut self,
        session_id: Uuid,
        submission: ComposerSubmission,
        prepared: anyhow::Result<PreparedSubmission>,
        cx: &mut Context<Self>,
    ) {
        if !self.submission_preparations.contains_key(&session_id) {
            Diagnostic::scoped("desktop.preparation_discarded", session_id, Uuid::nil()).warn();
            if let Ok(PreparedSubmission {
                driver: Some(Ok(unused)),
                ..
            }) = prepared
            {
                unused.discard();
            }
            return;
        }
        let selected = self.state.selected_session == Some(session_id);
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                self.record_preparation_failure(session_id, "workspace", &error);
                self.submission_preparations.remove(&session_id);
                if selected {
                    self.sync_transcript_rows();
                }
                let previous_kinds = if selected {
                    self.transcript_row_kinds.borrow().clone()
                } else {
                    Vec::new()
                };
                if let Some(session) = self.state.session_mut(session_id)
                    && session.status == SessionStatus::Connecting
                {
                    // The submission never reached a provider and its prompt
                    // returns to the composer, so the eagerly-begun turn and
                    // its message leave the transcript with it.
                    if let Some(turn_id) = session.active_turn_id() {
                        session.unwind_unstarted_turn(turn_id);
                    }
                    session.status = SessionStatus::Idle;
                }
                if selected {
                    self.reconcile_planned_worktree();
                    if self
                        .transcript_anchor
                        .get()
                        .is_some_and(|anchor| anchor.session_id == session_id)
                    {
                        self.transcript_anchor.set(None);
                        self.transcript_anchor_following.set(false);
                    }
                    self.splice_transcript_rows_after_visibility_change(&previous_kinds);
                }
                self.restore_paused_submission(session_id, submission, cx);
                self.show_toast(tr!("errors.create_worktree", error = error));
                cx.notify();
                return;
            }
        };
        // The turn began at accept time; it must still be the untouched one
        // this preparation belongs to. Cancellation is blocked while the
        // preparation set holds the session, so a mismatch means the session
        // was replaced under the preparation rather than a user action.
        let can_start = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .is_some_and(|session| {
                session.status == SessionStatus::Connecting
                    && session.turns.last().is_some_and(|turn| {
                        turn.status == TurnStatus::Running && !turn.provider_turn_started
                    })
            });
        if !can_start {
            Diagnostic::scoped("desktop.preparation_discarded", session_id, Uuid::nil()).warn();
            if let Some(Ok(unused)) = prepared.driver {
                unused.discard();
            }
            self.submission_preparations.remove(&session_id);
            cx.notify();
            return;
        }

        let mut prepared = prepared;
        if self.refresh_prepared_launch(session_id, &mut prepared, Some(&submission), cx) {
            return;
        }
        let PreparedSubmission {
            workspace,
            driver: prepared_driver,
            ..
        } = prepared;
        let workspace_changed = self.state.session_mut(session_id).is_some_and(|session| {
            let changed = session.workspace != workspace;
            session.workspace = workspace;
            changed
        });
        if selected && workspace_changed {
            self.invalidate_workspace_queries(cx);
            self.reload_clean_right_panel_file_editors(cx);
            self.ensure_right_panel_terminals(cx);
        }
        let driver = match prepared_driver {
            None => self
                .runtimes
                .get(&session_id)
                .map(|runtime| runtime.driver.clone())
                .ok_or_else(|| anyhow::anyhow!(tr!("errors.prepared_runtime_unavailable"))),
            Some(Ok(prepared)) => Ok(self.install_prepared_driver(session_id, prepared)),
            Some(Err(error)) => Err(error),
        };
        if let Some(runtime) = self.runtimes.get_mut(&session_id) {
            runtime.awaiting_text = None;
            runtime.stream_remeasure_pending = false;
            runtime.stream_phase = None;
            runtime.pending_permission = None;
            runtime.pending_user_input = None;
            runtime.last_active_at = Instant::now();
        }
        let driver_prompt = submission.prompt;
        let Some(session) = self.state.sessions.iter().find(|s| s.id == session_id) else {
            return;
        };
        let context = launcher_client::TurnContext {
            revision: None,
            expected: self.session_options(session).into(),
            display_content: submission.display_content,
            attachments: submission.attachments,
        };
        // The turn and its user message landed at accept time. Their ids go
        // with the prompt so every other client attached to the runtime
        // mirrors the same rows instead of minting its own.
        let (turn_id, message_id) = submitted_prompt_identity(session);
        match driver {
            Ok(driver) => {
                let mut event =
                    Diagnostic::scoped("desktop.prompt_prepared", session_id, Uuid::nil());
                event.runtime = self
                    .runtimes
                    .get(&session_id)
                    .map(|runtime| runtime.runtime_id);
                event.turn = turn_id;
                event.provider = Some(session.provider.id());
                let runtime = event.runtime;
                event.emit();
                let direct = submission.queued_message_id.is_none();
                let reply = driver.prompt(driver_prompt, turn_id, message_id, context);
                cx.spawn(async move |launcher, cx| {
                    let (error, refused) = match reply {
                        Err(error) => (error, true),
                        Ok(reply) => match reply.await {
                            Ok(()) => return,
                            Err(error) => {
                                let refused = launcher_client::DaemonClient::rejected_reply(&error);
                                (error, refused)
                            }
                        },
                    };
                    let _ = launcher.update(cx, |this, cx| {
                        if direct
                            && refused
                            && this.runtimes.get(&session_id).map(|r| r.runtime_id) == runtime
                            && let (Some(turn), Some(message)) = (turn_id, message_id)
                            && let Some(session) = this.state.session_mut(session_id)
                            && let Some(draft) = rejected_submission(session, turn, message)
                        {
                            if this.state.selected_session == Some(session_id) {
                                this.transcript_anchor.set(None);
                                this.transcript_anchor_following.set(false);
                                this.sync_transcript_rows();
                            }
                            this.restore_paused_submission(session_id, draft, cx);
                        }
                        this.show_warning_toast(format!("prompt: {error}"));
                        cx.notify();
                    });
                })
                .detach();
            }
            Err(error) => {
                self.record_preparation_failure(session_id, "driver", &error);
                let message = tr!("errors.start_agent", error = error);
                if let Some(session) = self.state.session_mut(session_id) {
                    session.status = SessionStatus::Failed;
                    session.push_message(MessageRole::Assistant, message);
                }
                self.finish_active_turn(session_id, TurnStatus::Failed);
            }
        }
        // From this point onward `cancel_turn` has either a live driver to
        // cancel or a settled startup failure. The next frame must therefore
        // show Stop (or Send after failure), never the preparation spinner.
        self.submission_preparations.remove(&session_id);
        cx.notify();
        // Persist on the next frame boundary. Saving is intentionally after
        // the spinner-to-Stop paint: SQLite or blob externalization must not
        // hold the final preparation frame motionless.
        cx.spawn(async move |launcher, cx| {
            cx.background_executor().timer(STREAM_FRAME_INTERVAL).await;
            let _ = launcher.update(cx, |launcher, _| launcher.save());
        })
        .detach();
    }

    fn record_preparation_failure(
        &self,
        session_id: Uuid,
        operation: &'static str,
        error: &anyhow::Error,
    ) {
        let mut event = Diagnostic::scoped("desktop.preparation_failed", session_id, Uuid::nil());
        if let Some(session) = self.state.sessions.iter().find(|s| s.id == session_id) {
            event.turn = session.active_turn_id();
            event.provider = Some(session.provider.id());
        }
        event.operation = Some(operation);
        event.classify_error_only(error.root_cause());
        event.error();
    }

    pub(super) fn collect_runtime_events(runtime: &mut SessionRuntime) {
        while let Ok(event) = runtime.events.try_recv() {
            runtime.pending_events.push_back(event);
        }
    }

    pub(super) fn drain_event_pump(&mut self, cx: &mut Context<Self>) -> EventPumpSchedule {
        // `|` on purpose: a busy provider must not starve the other result
        // queues just because its own drain reported a change first.
        let started = Instant::now();
        let mut timer = DrainTimer::new();
        let drivers_changed = self.drain_driver_events(cx, &mut timer);
        let providers_changed =
            self.drain_provider_probe_events() | self.drain_provider_detection_events();
        if providers_changed {
            self.sync_quota_availability(cx);
        }
        timer.stage("provider_discovery");
        let changed = drivers_changed
            | providers_changed
            | self.drain_provider_version_events()
            | self.drain_computer_permission_events()
            | self.drain_plan_usage_events(cx)
            | self.drain_daemon_quota_events(cx)
            | self.drain_daemon_provider_config_events(cx)
            | self.drain_daemon_settings_sync_events(cx);
        timer.stage("settings_and_quota");
        let catalog_changed = self.drain_task_state_sync_events(cx);
        let save_failed = if let Err(error) = self.store.poll_saves(&mut self.state) {
            launcher_diagnostics::failed("state.save_failed", &error);
            self.show_toast(tr!("errors.save_local_state", error = error));
            true
        } else {
            false
        };
        if changed || catalog_changed || save_failed {
            cx.notify();
        }
        timer.stage("task_sync");
        if std::mem::take(&mut self.workspace_queries_stale) {
            self.invalidate_selected_workspace_queries(cx);
        }
        if std::mem::take(&mut self.composer_sources_stale) {
            self.refresh_composer_sources(cx);
        }
        self.maybe_refresh_background_work(cx);
        timer.stage("workspace_refresh");
        timer.finish(started.elapsed());

        if self.runtimes.values().any(|runtime| {
            !runtime.pending_events.is_empty()
                || !runtime.events.is_empty()
                || runtime.stream_remeasure_pending
        }) {
            EventPumpSchedule::StreamFrame
        } else if let Some(delay) = self
            .background_output_refresh_delay()
            .into_iter()
            .chain(self.store.save_retry_delay())
            .chain(
                self.stream_state_dirty
                    .then(|| STREAM_SAVE_INTERVAL.saturating_sub(self.last_stream_save.elapsed())),
            )
            .min()
        {
            EventPumpSchedule::BackgroundOutput(delay)
        } else {
            EventPumpSchedule::Idle
        }
    }

    pub(super) fn drain_provider_probe_events(&mut self) -> bool {
        let mut changed = false;
        while let Ok((source, generation, probe)) = self.provider_probe_events.try_recv() {
            if source.is_disconnected() || !source.same_connection(&self.daemon.client()) {
                continue;
            }
            if self.provider_model_discoveries_pending.get(&probe.provider) != Some(&generation) {
                continue;
            }
            self.provider_model_discoveries_pending
                .remove(&probe.provider);
            if self
                .provider_probe(probe.provider)
                .is_some_and(|old| old.instance_id != probe.instance_id)
            {
                self.reset_instance_quota(probe.provider);
            }
            self.provider_page.invalidate_models(probe.provider);
            if let Some(existing) = self
                .probes
                .iter_mut()
                .find(|existing| existing.provider == probe.provider)
            {
                *existing = probe;
            } else {
                self.probes.push(probe);
            }
            changed = true;
        }
        changed
    }

    pub(super) fn drain_computer_permission_events(&mut self) -> bool {
        let mut changed = false;
        while let Ok((source, result)) = self.computer_permission_events.try_recv() {
            if !source.same_connection(&self.computer_peer) {
                continue;
            }
            self.computer_permission_request_pending = false;
            if !source.computer_authorized() {
                continue;
            }
            match result {
                Ok(permissions) => self.computer_permissions = permissions,
                Err(error) => self.show_toast(error),
            }
            changed = true;
        }
        changed
    }

    fn drain_driver_events(&mut self, cx: &mut Context<Self>, timer: &mut DrainTimer) -> bool {
        let session_ids = self.runtimes.keys().copied().collect::<Vec<_>>();
        let mut changed = false;
        let mut persisted_state_changed = false;
        let mut force_save = false;
        let mut selected_changed = false;
        // Bound catch-up after a burst. Always service at least one batch per
        // runtime, even if another runtime consumed the whole frame budget.
        let deadline = Instant::now() + Duration::from_millis(6);
        for session_id in session_ids {
            let Some(mut runtime) = self.runtimes.remove(&session_id) else {
                continue;
            };
            let follow_up_remeasure = std::mem::take(&mut runtime.stream_remeasure_pending);
            collect_driver_window(&runtime.events, &mut runtime.pending_events);
            launcher_diagnostics::pending(runtime.pending_events.len() + runtime.events.len());
            let mut runtime_changed = false;
            let mut checkpoint = false;
            let mut background_changed = false;
            let mut markdown_changed = false;
            let mut keep_runtime = true;
            while let Some(event) = runtime.pending_events.front() {
                let kind = stream_delta_kind(event);
                let event = if let Some(kind) = kind {
                    pop_stream_batch(&mut runtime.pending_events, kind)
                } else {
                    runtime.pending_events.pop_front()
                };
                let Some(event) = event else {
                    break;
                };
                let background_event = is_background_event(&event);
                let background_output_delta = matches!(
                    event,
                    DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta { .. })
                );
                checkpoint |= matches!(
                    event,
                    DriverEvent::Connected { .. }
                        | DriverEvent::AgentPresetSelected(_)
                        | DriverEvent::AutoTitleUpdated(_)
                        | DriverEvent::Permission { .. }
                        | DriverEvent::PromptSubmitted { .. }
                        | DriverEvent::SteerReceipt(_)
                        | DriverEvent::RequestResolved { .. }
                        | DriverEvent::SteerAccepted { .. }
                        | DriverEvent::SteerRejected { .. }
                        | DriverEvent::TurnFinished { .. }
                        | DriverEvent::TurnInterrupted
                        | DriverEvent::Error(_)
                        | DriverEvent::ProcessExited
                );
                // Reasoning is markdown too (the live peek renders it), and
                // this flag is also what routes the pump onto the coalesced
                // `StreamFrame` cadence: without it a reasoning-only drain
                // reported Idle, so every fast thinking chunk woke the pump
                // for an immediate drain-and-notify — 40+ full re-renders a
                // second, sailing straight past the 120 ms commit floor.
                markdown_changed |= matches!(
                    event,
                    DriverEvent::TextDelta(_) | DriverEvent::ReasoningDelta(_)
                );
                // Provider frames on a receipt-capable daemon are already
                // durable at this cursor. Only send back local mutations and
                // checkpoints, never a second snapshot for each delta.
                if matches!(event, DriverEvent::RuntimeEventCursorAdvanced(_)) {
                    // Persist replay progress, but an acknowledgement alone
                    // changes no rows (including after background output).
                    persisted_state_changed |= !runtime.driver.authoritative_stream();
                } else if background_output_delta {
                    // The registry batches log text into SharedString at 10Hz;
                    // repainting and saving for every provider chunk would
                    // turn a noisy command into UI-thread work.
                } else if background_event {
                    background_changed = true;
                } else {
                    runtime_changed = true;
                }
                let kind = match &event {
                    DriverEvent::TextDelta(_) => "text",
                    DriverEvent::ReasoningDelta(_) => "reasoning",
                    DriverEvent::RichActivity(_) | DriverEvent::Activity { .. } => "activity",
                    DriverEvent::TurnFinished { .. } => "turn_finished",
                    _ if background_event => "background_work",
                    DriverEvent::PromptSubmitted { .. } => "prompt",
                    DriverEvent::RuntimeEventCursorAdvanced(_) => "cursor",
                    _ => "driver_other",
                };
                let started = Instant::now();
                keep_runtime &= self.handle_driver_event(session_id, &mut runtime, event, true, cx);
                timer.driver_event(kind, started.elapsed(), session_id, runtime.runtime_id);
                if !keep_runtime
                    || (Instant::now() >= deadline
                        && !matches!(
                            runtime.pending_events.front(),
                            Some(DriverEvent::RuntimeEventCursorAdvanced(_))
                        ))
                {
                    break;
                }
            }
            runtime.stream_remeasure_pending = markdown_changed;
            let legacy_save = !runtime.driver.authoritative_stream();
            if keep_runtime {
                let restart = runtime.restart_when_idle
                    && self
                        .state
                        .sessions
                        .iter()
                        .any(|s| s.id == session_id && !s.is_busy());
                self.runtimes.insert(session_id, runtime);
                if restart {
                    self.reset_session_runtime(session_id);
                }
            }
            changed |= runtime_changed || background_changed;
            force_save |= checkpoint;
            persisted_state_changed |= runtime_changed && (legacy_save || checkpoint);
            // Acknowledgements, periodic background snapshots and follow-up
            // measurements must not keep the task animations running.
            if runtime_changed {
                motion::note_task_progress(cx);
            }
            if self.state.selected_session == Some(session_id)
                && (runtime_changed || follow_up_remeasure)
            {
                selected_changed = true;
            }
        }

        timer.stage("driver_batch");
        if !self.pending_queue_drains.is_empty() {
            let drains = std::mem::take(&mut self.pending_queue_drains);
            for session_id in drains {
                self.drain_queued_message(session_id, cx);
            }
            changed = true;
        }

        if persisted_state_changed {
            self.stream_state_dirty = true;
        }
        if selected_changed {
            self.remeasure_transcript_tail();
        }
        timer.stage("queue_and_layout");
        if self.stream_state_dirty
            && (force_save || self.last_stream_save.elapsed() >= STREAM_SAVE_INTERVAL)
        {
            self.save_task_projection();
        }
        timer.stage("task_save");
        changed || selected_changed
    }

    fn save_task_projection(&mut self) {
        self.last_stream_save = Instant::now();
        match self.store.save_tasks(&self.state) {
            Ok(()) => self.stream_state_dirty = false,
            Err(error) => {
                self.stream_state_dirty = true;
                launcher_diagnostics::failed("state.save_failed", &error);
                self.show_toast(tr!("errors.save_local_state", error = error));
            }
        }
    }
}

fn is_background_event(event: &DriverEvent) -> bool {
    matches!(
        event,
        DriverEvent::BackgroundWork(_) | DriverEvent::RestoreSubagents(_)
    )
}

fn has_buffered_turn_events(events: &VecDeque<DriverEvent>) -> bool {
    events.iter().any(|event| {
        !is_background_event(event) && !matches!(event, DriverEvent::RuntimeEventCursorAdvanced(_))
    })
}

// Leave excess payloads in the receiver until the next stream frame. Keep
// an already queued replay cursor with the event at the window boundary.
pub(super) fn collect_driver_window(
    events: &Receiver<DriverEvent>,
    pending: &mut VecDeque<DriverEvent>,
) {
    const WINDOW: usize = 1024;
    let room = WINDOW.saturating_sub(pending.len());
    pending.extend(events.try_iter().take(room));
    if pending.len() == WINDOW
        && !matches!(
            pending.back(),
            Some(DriverEvent::RuntimeEventCursorAdvanced(_))
        )
        && let Ok(event) = events.try_recv()
    {
        pending.push_back(event);
    }
}

// Keep only the slowest stage and handler, with no per-event allocations.
struct DrainTimer {
    last: Instant,
    slowest: (&'static str, Duration),
    handler: (&'static str, Duration),
    handler_scope: Option<(Uuid, Uuid)>,
    count: usize,
}

impl DrainTimer {
    fn new() -> Self {
        Self {
            last: Instant::now(),
            slowest: ("", Duration::ZERO),
            handler: ("", Duration::ZERO),
            handler_scope: None,
            count: 0,
        }
    }

    fn stage(&mut self, name: &'static str) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last);
        self.last = now;
        if elapsed > self.slowest.1 {
            self.slowest = (name, elapsed);
        }
    }

    fn driver_event(
        &mut self,
        name: &'static str,
        elapsed: Duration,
        session: Uuid,
        runtime: Uuid,
    ) {
        self.count += 1;
        if elapsed > self.handler.1 {
            self.handler = (name, elapsed);
            self.handler_scope = Some((session, runtime));
        }
    }

    fn finish(self, elapsed: Duration) {
        launcher_diagnostics::drained(elapsed);
        if elapsed < Duration::from_millis(50) {
            return;
        }
        let mut event = launcher_diagnostics::Event::new("desktop.slow_drain");
        event.operation = Some(self.slowest.0);
        event.elapsed_ms = Some(elapsed.as_millis() as u64);
        event.stage_ms = Some(self.slowest.1.as_millis() as u64);
        event.count = Some(self.count);
        if let Some((session, runtime)) = self.handler_scope {
            event.session = Some(session);
            event.runtime = Some(runtime);
            event.source = Some(self.handler.0);
            event.handler_ms = Some(self.handler.1.as_millis() as u64);
        }
        event.warn();
    }
}

// A queued row stays visible until the daemon publishes Pending. Repeated
// clicks in that interval must neither resend it nor reserve a second slot.
fn dispatch_steer<T>(
    pending: &mut VecDeque<ComposerSubmission>,
    message: QueuedMessage,
    send: impl FnOnce(QueuedMessage) -> anyhow::Result<T>,
) -> Result<Option<T>, (anyhow::Error, Box<ComposerSubmission>)> {
    if pending
        .iter()
        .any(|s| s.queued_message_id == Some(message.id))
    {
        return Ok(None);
    }
    let result = send(message.clone());
    let submission = ComposerSubmission::from_queued_message(message);
    match result {
        Ok(reply) => {
            pending.push_back(submission);
            Ok(Some(reply))
        }
        Err(error) => Err((error, Box::new(submission))),
    }
}

fn unconfirmed_steer_draft(
    session: &AgentSession,
    pending: &VecDeque<ComposerSubmission>,
    id: Uuid,
) -> Option<ComposerSubmission> {
    if session
        .pending_steers
        .iter()
        .flatten()
        .any(|row| row.id == id)
        || session.queued_messages.iter().any(|row| row.id == id)
        || session.messages.iter().any(|message| message.id == id)
    {
        return None;
    }
    pending
        .iter()
        .find(|s| s.queued_message_id == Some(id))
        .cloned()
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    #[test]
    fn a_refused_prompt_restores_only_the_matching_unstarted_turn() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        let turn = session.begin_turn("look here");
        let message = session.messages.last().unwrap().id;
        assert!(rejected_submission(&mut session, turn, Uuid::new_v4()).is_none());
        let mut running = session.clone();
        running.mark_active_turn_provider_started();
        assert!(rejected_submission(&mut running, turn, message).is_none());
        let draft = rejected_submission(&mut session, turn, message).unwrap();
        assert_eq!(draft.prompt, "look here");
        assert!(session.active_turn_id().is_none());
        assert!(rejected_submission(&mut session, turn, message).is_none());
    }

    #[test]
    fn unsent_steers_recover_presentation_and_lost_acks_do_not_requeue() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Cursor);
        session.begin_turn("running");
        let mut pending = VecDeque::new();
        let message = QueuedMessage::with_presentation(
            "expanded @attachment",
            Some("/skill".into()),
            vec![MessageAttachment {
                name: "attachment".into(),
                mention: "attachment".into(),
                path: "/tmp/attachment".into(),
                is_dir: false,
                is_image: false,
                tag: None,
                blob_reference: Some("blob".into()),
            }],
        );
        let id = message.id;
        let (_, draft) =
            dispatch_steer::<()>(&mut pending, message.clone(), |_| anyhow::bail!("closed"))
                .unwrap_err();
        assert_eq!(draft.display_content.as_deref(), Some("/skill"));
        assert_eq!(draft.attachments[0].blob_reference.as_deref(), Some("blob"));
        assert!(pending.is_empty());
        let reply = dispatch_steer(&mut pending, message.clone(), |_| Ok("waiting")).unwrap();
        assert_eq!(reply, Some("waiting"));
        let duplicate =
            dispatch_steer::<()>(&mut pending, message.clone(), |_| panic!("resent")).unwrap();
        assert!(duplicate.is_none());
        assert_eq!(pending.len(), 1);
        let draft = unconfirmed_steer_draft(&session, &pending, id).unwrap();
        assert_eq!(draft.queued_message_id, Some(id));
        assert_eq!(draft.display_content.as_deref(), Some("/skill"));
        assert!(session.queued_messages.is_empty());
        session.queued_messages.push(message.clone());
        assert!(unconfirmed_steer_draft(&session, &pending, id).is_none());
        session.apply_steer_receipt(&launcher_protocol::model::SteerReceipt {
            turn_id: session.active_turn_id().unwrap(),
            submission: message,
            outcome: launcher_protocol::model::SteerOutcome::Pending,
            evidence: None,
            reason: None,
        });
        assert!(session.queued_messages.is_empty());
        assert!(unconfirmed_steer_draft(&session, &pending, id).is_none());
    }

    #[test]
    fn a_cold_launch_is_rechecked_after_worktree_preparation() {
        let launched = DriverStartOptions {
            binary: "cli".into(),
            cwd: "/repo/worktree".into(),
            mode: RuntimeMode::FullAccess,
            model: None,
            reasoning_effort: None,
            service_tier: None,
            context_window: None,
            agent_preset: None,
            computer_use_enabled: false,
            provider_cursor: None,
        };
        let matches = |kind, latest: &DriverStartOptions| {
            launch_still_matches((ProviderKind::Codex, &launched), (kind, latest))
        };
        assert!(matches(ProviderKind::Codex, &launched));
        assert!(!matches(ProviderKind::Claude, &launched));
        assert!(!matches(
            ProviderKind::Codex,
            &DriverStartOptions {
                mode: RuntimeMode::Ask,
                ..launched.clone()
            }
        ));
        assert!(!matches(
            ProviderKind::Codex,
            &DriverStartOptions {
                model: Some("updated".into()),
                ..launched.clone()
            }
        ));
    }

    #[test]
    fn a_queued_prompt_waits_for_steer_replies_and_exit_but_not_background_work() {
        let mut events = VecDeque::from([
            DriverEvent::BackgroundWork(BackgroundWorkEvent::ReconcileLive { items: vec![] }),
            DriverEvent::RestoreSubagents(vec![]),
            DriverEvent::SteerRejected {
                message: "follow-up".into(),
                reason: "turn ended".into(),
            },
            DriverEvent::ProcessExited,
        ]);
        assert!(has_buffered_turn_events(&events));
        events.pop_back();
        assert!(has_buffered_turn_events(&events));
        events.pop_back();
        assert!(!has_buffered_turn_events(&events));
    }
}

#[cfg(test)]
mod response_fork_title_tests {
    use super::next_response_fork_title;

    #[test]
    fn response_fork_titles_advance_one_numbered_sequence() {
        assert_eq!(
            next_response_fork_title("Fix the bug", ["Fix the bug"]),
            "Fix the bug (2)"
        );
        assert_eq!(
            next_response_fork_title(
                "Fix the bug",
                ["Fix the bug", "Fix the bug (2)", "Fix the bug (4)"]
            ),
            "Fix the bug (5)"
        );
        assert_eq!(
            next_response_fork_title("Fix the bug (2)", ["Fix the bug", "Fix the bug (2)"]),
            "Fix the bug (3)"
        );
        assert_eq!(
            next_response_fork_title("Plan (2026)", ["Plan (2026)"]),
            "Plan (2026) (2)"
        );
    }
}

#[cfg(test)]
mod restart_tests {
    use super::*;

    #[test]
    fn provider_restart_only_targets_attached_sessions_of_the_chosen_provider() {
        let project = Uuid::new_v4();
        let mut sessions = [
            AgentSession::new(project, ProviderKind::Codex),
            AgentSession::new(project, ProviderKind::Claude),
            AgentSession::new(project, ProviderKind::Codex),
            AgentSession::new(project, ProviderKind::Codex),
        ];
        sessions[1].status = SessionStatus::Working;
        sessions[2].status = SessionStatus::Failed;
        let targets = provider_restart_targets(
            &sessions,
            ProviderKind::Codex,
            |id| id != sessions[3].id,
            |id| id == sessions[1].id,
        )
        .unwrap();
        assert_eq!(
            targets.iter().map(|s| s.id).collect::<Vec<_>>(),
            [sessions[0].id, sessions[2].id]
        );
        assert!(
            provider_restart_targets(&sessions, ProviderKind::Codex, |_| false, |_| false)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn provider_restart_rejects_the_whole_batch_when_one_session_is_in_use() {
        let project = Uuid::new_v4();
        let provider = ProviderKind::Codex;
        let mut sessions = [
            AgentSession::new(project, provider),
            AgentSession::new(project, provider),
        ];
        assert!(
            provider_restart_targets(&sessions, provider, |_| true, |id| id == sessions[1].id)
                .is_none()
        );
        for status in [
            SessionStatus::Connecting,
            SessionStatus::Working,
            SessionStatus::Waiting,
            SessionStatus::Background,
        ] {
            sessions[1].status = status;
            assert!(provider_restart_targets(&sessions, provider, |_| true, |_| false).is_none());
        }
        sessions[1].begin_turn("pending");
        sessions[1].status = SessionStatus::Idle;
        assert!(provider_restart_targets(&sessions, provider, |_| true, |_| false).is_none());
    }
}

#[cfg(test)]
mod version_tests {
    use crate::model::parse_cli_version;

    #[test]
    fn parses_common_cli_version_banners() {
        assert_eq!(
            parse_cli_version("codex-cli 0.45.0\n"),
            Some("0.45.0".to_owned())
        );
        assert_eq!(
            parse_cli_version("2.1.24 (Claude Code)\n"),
            Some("2.1.24".to_owned())
        );
        assert_eq!(
            parse_cli_version("v1.3.0-beta.2"),
            Some("1.3.0-beta.2".to_owned())
        );
        assert_eq!(
            parse_cli_version("\nAmp CLI version 0.9.12\n"),
            Some("0.9.12".to_owned())
        );
        assert_eq!(parse_cli_version("not a version"), None);
        assert_eq!(parse_cli_version(""), None);
    }

    #[test]
    fn version_requires_a_dotted_number_not_a_bare_digit() {
        // "2024" alone or a hash must not read as a version.
        assert_eq!(parse_cli_version("build 2024 f3a9c1"), None);
        assert_eq!(
            parse_cli_version("cursor-agent 2025.09.12-4f8d8e2"),
            Some("2025.09.12-4f8d8e2".to_owned())
        );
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
            source: None,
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
