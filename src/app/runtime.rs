use super::*;

fn workspace_ack(
    workspace: &launcher_client::WorkspaceClient,
    operation: launcher_client::WorkspaceOperation,
) -> anyhow::Result<()> {
    match workspace.request(operation)? {
        launcher_client::WorkspaceResult::Ack => Ok(()),
        _ => anyhow::bail!("the daemon returned an invalid workspace response"),
    }
}

fn workspace_has_ref(
    workspace: &launcher_client::WorkspaceClient,
    cwd: &Path,
    git_ref: &str,
) -> anyhow::Result<bool> {
    match workspace.request(launcher_client::WorkspaceOperation::HasRef {
        cwd: cwd.to_path_buf(),
        git_ref: git_ref.to_owned(),
    })? {
        launcher_client::WorkspaceResult::Bool { value } => Ok(value),
        _ => anyhow::bail!("the daemon returned an invalid checkpoint response"),
    }
}

fn start_driver(mut request: DriverStartRequest, cwd: PathBuf) -> anyhow::Result<PreparedDriver> {
    request.options.cwd = cwd;
    let (event_tx, events) = driver::event_channel(request.event_wake);
    let (runtime_id, handle) = driver::start_remote(
        request.daemon,
        request.session_id,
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
    } = response
    else {
        anyhow::bail!("launcher-daemon returned an invalid runtime attachment response");
    };
    let Some(runtime_id) = runtime_id else {
        return Ok(None);
    };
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
        session.runtime_event_cursor,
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

// A reconnect can read a completed turn while Git is still working.
// Wait only for the saved checkpoint. A second CaptureTurn could include
// files from the next turn, and a full hydration would observe its queue.
fn read_published_checkpoint(
    client: &launcher_client::DaemonClient,
    session_id: Uuid,
    turn_id: Uuid,
) -> anyhow::Result<Option<Checkpoint>> {
    use launcher_client::{Command, ResponsePayload, WorkspaceOperation, WorkspaceResult};
    if !client
        .daemon_info()
        .capabilities
        .iter()
        .any(|c| c == "readCheckpoint")
    {
        return Ok(None);
    }
    let ResponsePayload::Workspace {
        result: WorkspaceResult::Checkpoint { checkpoint },
    } = client.request(
        Uuid::nil(),
        Uuid::nil(),
        Command::Workspace {
            operation: WorkspaceOperation::ReadCheckpoint {
                session_id,
                turn_id,
            },
        },
    )?
    else {
        return Ok(None);
    };
    Ok(Some(checkpoint))
}

fn merge_published_checkpoint(
    session: &mut AgentSession,
    turn_id: Uuid,
    checkpoint: Checkpoint,
) -> bool {
    let Some(turn) = session.turns.iter_mut().rev().find(|t| t.id == turn_id) else {
        return false;
    };
    if turn.turn_count != checkpoint.turn_count || turn.checkpoint.is_some() {
        return false;
    }
    turn.checkpoint = Some(checkpoint);
    true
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
        ..
    } = response
    else {
        anyhow::bail!("launcher-daemon returned an invalid task-state response");
    };
    launcher_client::projectless::set_workspace_root(projectless_root);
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

/// A prompt raced discovery, or the checkout disappeared after inspection.
/// Return the draft before starting a provider so the user can back up files.
#[derive(Debug)]
struct MissingRollbackNotice(PathBuf);

impl std::fmt::Display for MissingRollbackNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&tr!("workspace.rollback_retry"))
    }
}

fn pre_turn_checkpoint_warning(
    response: anyhow::Result<launcher_client::WorkspaceResult>,
    path: &Path,
    needs_notice: bool,
) -> anyhow::Result<Option<String>> {
    use launcher_client::WorkspaceResult;
    let error = match response {
        Ok(WorkspaceResult::Bool { value: false }) if needs_notice => {
            anyhow::bail!(MissingRollbackNotice(path.to_owned()));
        }
        // Ack is the only response older daemons can send. The composer's
        // branch query still warns before submission in that case.
        Ok(WorkspaceResult::Bool { .. } | WorkspaceResult::Ack) => return Ok(None),
        Ok(_) => anyhow::anyhow!("the daemon returned an invalid checkpoint response"),
        Err(error) => error,
    };
    Ok(Some(tr!(
        "errors.capture_pre_turn_checkpoint",
        error = error
    )))
}

/// Perform every blocking operation between accepting a submission and
/// starting its provider. This function is called only from the background
/// executor; the UI thread owns applying the returned workspace afterward.
fn prepare_submission(
    workspace_client: launcher_client::WorkspaceClient,
    project: Project,
    workspace: SessionWorkspace,
    driver_start: Option<anyhow::Result<DriverStartRequest>>,
    session_id: Uuid,
    prompt: &str,
    turn_count: usize,
    needs_rollback_notice: bool,
) -> anyhow::Result<PreparedSubmission> {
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
    let project_path = workspace.path().unwrap_or(&project.path);

    // Every turn gets its own immutable starting snapshot. Reusing the prior
    // response's ending ref would attribute branch switches or terminal edits
    // made between turns to the next response.
    let checkpoint_warning = pre_turn_checkpoint_warning(
        workspace_client.request(launcher_client::WorkspaceOperation::CaptureTurnStart {
            cwd: project_path.to_path_buf(),
            session_id,
            turn_count,
            report_available: Some(true),
        }),
        project_path,
        needs_rollback_notice,
    )?;

    // Process startup can synchronously resolve executables, bind sockets,
    // and spawn children. It belongs behind the same animated preparation
    // boundary as Git work, otherwise the last spinner frame visibly freezes
    // just before Stop appears.
    let driver = driver_start.map(|request| {
        request.and_then(|request| start_driver(request, project_path.to_path_buf()))
    });

    Ok(PreparedSubmission {
        workspace,
        checkpoint_warning,
        driver,
    })
}

/// Everything a past-message resend needs after the UI accepts it.
///
/// The request owns only thread-safe snapshots. Git, provider RPCs, process
/// startup, and native transcript reads all happen in
/// [`perform_message_rewind`] on the background executor.
struct MessageRewindRequest {
    workspace_client: launcher_client::WorkspaceClient,
    session_id: Uuid,
    provider: ProviderKind,
    provider_cursor: Option<ProviderResumeCursor>,
    session_title: String,
    /// Cursor has no native branch API, so its background helper needs the
    /// retained visible transcript. Other providers avoid cloning a long task
    /// on the click path entirely.
    cursor_source: Option<AgentSession>,
    project_path: PathBuf,
    retained_turn_count: usize,
    previous_turn_count: usize,
    rollback_turns: usize,
    provider_turn_count: usize,
    provider_resume_at: Option<String>,
    binary: Option<PathBuf>,
    driver: Option<DriverHandle>,
    driver_start: Option<DriverStartRequest>,
}

struct PreparedMessageRewind {
    authoritative: Option<AgentSession>,
    provider_rewind_cursor: Option<ProviderResumeCursor>,
    claude_fork: Option<launcher_client::provider_session::ProviderSessionFork>,
    prepared_driver: Option<PreparedDriver>,
    reset_native_session: bool,
    cleanup_error: Option<String>,
}

fn perform_message_rewind(
    mut request: MessageRewindRequest,
) -> Result<PreparedMessageRewind, String> {
    let session_id = request.session_id;
    let turn_start_ref =
        checkpoint::turn_start_ref(session_id, request.retained_turn_count.saturating_add(1));
    let retained_ref = checkpoint::checkpoint_ref(session_id, request.retained_turn_count);
    let restore_ref = if workspace_has_ref(
        &request.workspace_client,
        &request.project_path,
        &turn_start_ref,
    )
    .map_err(|error| error.to_string())?
    {
        turn_start_ref
    } else {
        retained_ref
    };
    if !workspace_has_ref(
        &request.workspace_client,
        &request.project_path,
        &restore_ref,
    )
    .map_err(|error| error.to_string())?
    {
        return Err(tr!("session.pre_turn_checkpoint_missing"));
    }

    let safety_ref = format!(
        "refs/launcher/revert-backup-{session_id}-{}",
        Uuid::new_v4()
    );
    workspace_ack(
        &request.workspace_client,
        launcher_client::WorkspaceOperation::CaptureRef {
            cwd: request.project_path.clone(),
            git_ref: safety_ref.clone(),
        },
    )
    .map_err(|error| tr!("errors.create_rewind_snapshot", error = error))?;
    if let Err(error) = workspace_ack(
        &request.workspace_client,
        launcher_client::WorkspaceOperation::RestoreRef {
            cwd: request.project_path.clone(),
            git_ref: restore_ref.clone(),
        },
    ) {
        return Err(
            match workspace_ack(
                &request.workspace_client,
                launcher_client::WorkspaceOperation::RestoreRef {
                    cwd: request.project_path.clone(),
                    git_ref: safety_ref.clone(),
                },
            ) {
                Ok(()) => {
                    let _ = workspace_ack(
                        &request.workspace_client,
                        launcher_client::WorkspaceOperation::DeleteRef {
                            cwd: request.project_path.clone(),
                            git_ref: safety_ref.clone(),
                        },
                    );
                    tr!("errors.restore_checkpoint", error = error)
                }
                Err(restore_error) => tr!(
                    "errors.restore_checkpoint_and_safety",
                    error = error,
                    restore_error = restore_error,
                    safety_ref = safety_ref
                ),
            },
        );
    }

    let provider_rewind = perform_provider_rewind(&mut request);
    let (provider_rewind_cursor, claude_fork, prepared_driver) = match provider_rewind {
        Ok(rewind) => rewind,
        Err(error) => {
            return Err(
                match workspace_ack(
                    &request.workspace_client,
                    launcher_client::WorkspaceOperation::RestoreRef {
                        cwd: request.project_path.clone(),
                        git_ref: safety_ref.clone(),
                    },
                ) {
                    Ok(()) => {
                        let _ = workspace_ack(
                            &request.workspace_client,
                            launcher_client::WorkspaceOperation::DeleteRef {
                                cwd: request.project_path.clone(),
                                git_ref: safety_ref.clone(),
                            },
                        );
                        tr!("errors.rollback_rejected_workspace_restored", error = error)
                    }
                    Err(restore_error) => tr!(
                        "errors.rollback_and_safety_failed",
                        error = error,
                        restore_error = restore_error,
                        safety_ref = safety_ref
                    ),
                },
            );
        }
    };

    let _ = workspace_ack(
        &request.workspace_client,
        launcher_client::WorkspaceOperation::DeleteRef {
            cwd: request.project_path.clone(),
            git_ref: safety_ref,
        },
    );
    let cleanup_error = workspace_ack(
        &request.workspace_client,
        launcher_client::WorkspaceOperation::DeleteTurnRefsAfter {
            cwd: request.project_path.clone(),
            session_id,
            retained_turn_count: request.retained_turn_count,
            previous_turn_count: request.previous_turn_count,
        },
    )
    .err()
    .map(|error| error.to_string());

    Ok(PreparedMessageRewind {
        authoritative: None,
        provider_rewind_cursor,
        claude_fork,
        prepared_driver,
        reset_native_session: request.rollback_turns > 0
            && request.retained_turn_count == 0
            && matches!(
                request.provider,
                ProviderKind::Antigravity
                    | ProviderKind::Claude
                    | ProviderKind::Cursor
                    | ProviderKind::Grok
            ),
        cleanup_error,
    })
}

type ProviderRewindResult = (
    Option<ProviderResumeCursor>,
    Option<launcher_client::provider_session::ProviderSessionFork>,
    Option<PreparedDriver>,
);

fn perform_provider_rewind(
    request: &mut MessageRewindRequest,
) -> anyhow::Result<ProviderRewindResult> {
    let provider = request.provider;
    let reset_native_session = request.rollback_turns > 0
        && request.retained_turn_count == 0
        && matches!(
            provider,
            ProviderKind::Antigravity
                | ProviderKind::Claude
                | ProviderKind::Cursor
                | ProviderKind::Grok
        );
    if request.rollback_turns == 0 || reset_native_session {
        return Ok((None, None, None));
    }

    match provider {
        ProviderKind::Claude => {
            let Some(ProviderResumeCursor::Claude {
                session_id: native_session_id,
                ..
            }) = request.provider_cursor.as_ref()
            else {
                anyhow::bail!(tr!(
                    "errors.provider_native_cursor_unavailable",
                    provider = "Claude"
                ));
            };
            let fork = request.workspace_client.fork_provider_session(
                launcher_client::provider_session::ProviderSessionForkRequest::Claude {
                    session_id: native_session_id.clone(),
                    resume_at: request.provider_resume_at.clone(),
                    turn_count: request.provider_turn_count,
                    title: tr!(
                        "session.rewind_title",
                        title = request.session_title.as_str()
                    ),
                },
            )?;
            Ok((None, Some(fork), None))
        }
        ProviderKind::OpenCode => {
            let cursor = if let Some(driver) = request.driver.as_ref() {
                driver.rollback(request.rollback_turns)?.ok_or_else(|| {
                    anyhow::anyhow!("OpenCode returned no cursor for the rewound session")
                })?
            } else {
                let Some(ProviderResumeCursor::OpenCode {
                    session_id: native_session_id,
                    ..
                }) = request.provider_cursor.as_ref()
                else {
                    anyhow::bail!(tr!(
                        "errors.provider_native_cursor_unavailable",
                        provider = "OpenCode"
                    ));
                };
                let binary = request.binary.as_deref().ok_or_else(|| {
                    anyhow::anyhow!(tr!("errors.provider_not_found", provider = "OpenCode"))
                })?;
                request
                    .workspace_client
                    .fork_provider_session(
                        launcher_client::provider_session::ProviderSessionForkRequest::OpenCode {
                            binary: binary.to_owned(),
                            session_id: native_session_id.clone(),
                            turn_count: request.provider_turn_count,
                        },
                    )?
                    .cursor
            };
            Ok((Some(cursor), None, None))
        }
        ProviderKind::Amp => {
            let Some(ProviderResumeCursor::Amp {
                thread_id: native_thread_id,
                fork_context,
            }) = request.provider_cursor.as_ref()
            else {
                anyhow::bail!(tr!(
                    "errors.provider_native_thread_cursor_unavailable",
                    provider = "Amp"
                ));
            };
            let binary = request.binary.as_deref().ok_or_else(|| {
                anyhow::anyhow!(tr!("errors.provider_not_found", provider = "Amp"))
            })?;
            let cursor = request
                .workspace_client
                .fork_provider_session(
                    launcher_client::provider_session::ProviderSessionForkRequest::Amp {
                        binary: binary.to_owned(),
                        cwd: request.project_path.clone(),
                        thread_id: native_thread_id.clone(),
                        fork_context: fork_context.clone(),
                        turn_count: request.provider_turn_count,
                    },
                )?
                .cursor;
            Ok((Some(cursor), None, None))
        }
        ProviderKind::Antigravity => {
            let source = request.cursor_source.as_ref().ok_or_else(|| {
                anyhow::anyhow!(tr!(
                    "errors.provider_launcher_task_unavailable",
                    provider = "Antigravity"
                ))
            })?;
            Ok((
                Some(
                    request
                        .workspace_client
                        .fork_provider_session(
                            launcher_client::provider_session::ProviderSessionForkRequest::Antigravity {
                                source: source.clone(),
                                turn_count: request.retained_turn_count,
                            },
                        )?
                        .cursor,
                ),
                None,
                None,
            ))
        }
        ProviderKind::Cursor => {
            let source = request.cursor_source.as_ref().ok_or_else(|| {
                anyhow::anyhow!(tr!(
                    "errors.provider_launcher_task_unavailable",
                    provider = "Cursor"
                ))
            })?;
            Ok((
                Some(
                    request
                        .workspace_client
                        .fork_provider_session(
                            launcher_client::provider_session::ProviderSessionForkRequest::Cursor {
                                source: source.clone(),
                                turn_count: request.retained_turn_count,
                            },
                        )?
                        .cursor,
                ),
                None,
                None,
            ))
        }
        ProviderKind::Grok => {
            let Some(ProviderResumeCursor::Grok {
                session_id: native_session_id,
            }) = request.provider_cursor.as_ref()
            else {
                anyhow::bail!(tr!(
                    "errors.provider_native_cursor_unavailable",
                    provider = "Grok"
                ));
            };
            let binary = request.binary.as_deref().ok_or_else(|| {
                anyhow::anyhow!(tr!("errors.provider_not_found", provider = "Grok Build"))
            })?;
            let cursor = request
                .workspace_client
                .fork_provider_session(
                    launcher_client::provider_session::ProviderSessionForkRequest::Grok {
                        binary: binary.to_owned(),
                        cwd: request.project_path.clone(),
                        session_id: native_session_id.clone(),
                        turn_count: request.provider_turn_count,
                    },
                )?
                .cursor;
            Ok((Some(cursor), None, None))
        }
        ProviderKind::Codex | ProviderKind::DeepSeek | ProviderKind::OhMyPi | ProviderKind::Pi => {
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
                let prepared = start_driver(start, request.project_path.clone())?;
                let driver = prepared.handle.clone();
                prepared_driver = Some(prepared);
                driver
            };
            let cursor = driver.rollback(request.rollback_turns)?;
            Ok((cursor, None, prepared_driver))
        }
        // Unreachable through the UI, which hides rewinding for providers that
        // answer `supports_conversation_rollback` with false.
        ProviderKind::Fx | ProviderKind::Kimi => Err(anyhow::anyhow!(tr!(
            "errors.provider_turn_branching_unsupported",
            provider = provider.display_name()
        ))),
    }
}

/// Everything a response fork needs after the click has been accepted.
///
/// The session is a point-in-time snapshot: provider branching may take long
/// enough for the user to navigate elsewhere, but the resulting task must
/// still end at the response they chose. Provider RPCs, process startup,
/// native transcript I/O, and Git ref copying are all performed by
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
    checkpoint_warning: Option<String>,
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

    let fork_id = forked.id;
    for turn in &mut forked.turns {
        if let Some(checkpoint) = turn.checkpoint.as_mut() {
            checkpoint.git_ref = checkpoint::checkpoint_ref(fork_id, checkpoint.turn_count);
        }
    }
    let checkpoint_warning = workspace_ack(
        &request.workspace_client,
        launcher_client::WorkspaceOperation::CopySessionRefs {
            cwd: request.source_workspace_path.clone(),
            source_session_id: request.source.id,
            target_session_id: fork_id,
            through_turn_count: request.turn_count,
        },
    )
    .err()
    .map(|error| error.to_string());

    Ok(PreparedResponseFork {
        committed: false,
        forked,
        prepared_driver,
        checkpoint_warning,
    })
}

impl Launcher {
    pub(super) fn restart_task_state_sync(&self) {
        let clients = self.daemon.subscribe_clients();
        let external = self.daemon.is_remote();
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
                    if external && !client.is_disconnected() {
                        if let Ok(launcher_client::ResponsePayload::Settings { settings }) = client
                            .request(
                                Uuid::nil(),
                                Uuid::nil(),
                                launcher_client::Command::GetSettings,
                            )
                        {
                            let _ = settings_tx.send(settings);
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
                                    if settings_tx.send(settings).is_err() {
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
                                if provider_config_tx.send(provider).is_err() {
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
                                if quota_tx.send(provider).is_err() {
                                    return;
                                }
                                signal_event_pump(&event_wake);
                            }
                        }
                    };
                }
            })
            .ok();
    }

    fn drain_daemon_settings_sync_events(&mut self, cx: &mut Context<Self>) -> bool {
        let mut latest = None;
        while let Ok(settings) = self.daemon_settings_sync_events.try_recv() {
            latest = Some(settings);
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
        while let Ok(provider) = self.daemon_provider_config_events.try_recv() {
            updated.insert(provider);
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
        while let Ok(provider) = self.daemon_quota_events.try_recv() {
            updated.insert(provider);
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
                eprintln!("could not refresh daemon task state: {error}");
                false
            }
        }
    }

    fn apply_remote_task_state(
        &mut self,
        mut snapshot: RemoteTaskStateSnapshot,
        cx: &mut Context<Self>,
    ) {
        if snapshot
            .source
            .as_ref()
            .is_some_and(|client| !client.same_connection(&self.daemon.client()))
        {
            return;
        }
        let initial = self.daemon.is_remote() && self.state.sessions.is_empty();
        if initial
            && self.composer_draft_save_generation == 0
            && let Some(drafts) = snapshot.drafts.take()
            && self.composer_draft_store.adopt_initial_drafts(&drafts)
        {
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
                    self.refresh_recovered_checkpoint(full.id, cx);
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
                    if self
                        .store
                        .may_replace_session(&self.state, session_id, started)
                    {
                        self.state.sessions[index] = session;
                    }
                    self.install_prepared_driver(session_id, prepared);
                    self.refresh_recovered_checkpoint(session_id, cx);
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
                eprintln!("could not attach desktop to daemon session {session_id}: {error:#}");
            }
        }
    }

    fn refresh_recovered_checkpoint(&self, session_id: Uuid, cx: &mut Context<Self>) {
        let Some(turn) = self
            .state
            .sessions
            .iter()
            .find(|s| s.id == session_id)
            .and_then(|s| s.turns.last())
            .filter(|t| t.status != TurnStatus::Running && t.checkpoint.is_none())
        else {
            return;
        };
        if self.checkpoint_capture_pending(session_id, turn.turn_count) {
            return;
        }
        let turn_id = turn.id;
        let daemon = self.daemon.clone();
        cx.spawn(async move |launcher, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let client = daemon.client();
                    let result = read_published_checkpoint(&client, session_id, turn_id);
                    (client, result)
                })
                .await;
            let (client, Ok(Some(checkpoint))) = result else {
                return;
            };
            let _ = launcher.update(cx, |launcher, cx| {
                if client.is_disconnected() {
                    return;
                }
                let previous = launcher.snapshot_selected_transcript_rows(session_id);
                // Do not dirty the transcript or replace later live events.
                if let Some(session) = launcher
                    .state
                    .sessions
                    .iter_mut()
                    .find(|s| s.id == session_id)
                    && merge_published_checkpoint(session, turn_id, checkpoint)
                {
                    launcher.invalidate_checkpoint_refs();
                    if let Some(previous) = previous {
                        launcher.splice_transcript_rows_after_visibility_change(&previous);
                        launcher.remeasure_changed_files(turn_id);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn interrupt_orphaned_runtime(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        let project_paths = self
            .state
            .projects
            .iter()
            .map(|project| (project.id, project.path.clone()))
            .collect::<HashMap<_, _>>();
        let mut checkpoint = None;
        if let Some(session) = self.state.session_mut(session_id) {
            if !session.status.is_busy() {
                return;
            }
            session.status = SessionStatus::Idle;
            let interrupted_turn_count = session
                .turns
                .last_mut()
                .filter(|turn| turn.status == TurnStatus::Running)
                .map(|turn| {
                    turn.status = TurnStatus::Interrupted;
                    turn.completed_at = Some(unix_time());
                    turn.turn_count
                });
            if let Some(turn_count) = interrupted_turn_count {
                let project_path = session
                    .workspace
                    .path()
                    .map(Path::to_path_buf)
                    .or_else(|| project_paths.get(&session.project_id).cloned());
                checkpoint = project_path.map(|project_path| PendingCheckpointCapture {
                    session_id,
                    turn_count,
                    project_path,
                });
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
        if let Some(checkpoint) = checkpoint {
            self.pending_checkpoint_captures.push(checkpoint);
            self.start_pending_checkpoint_captures(cx);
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
                if provider_probe_tx.send((generation, discovered)).is_ok() {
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
                let request = self.driver_start_request_for_session(session, cwd.to_owned())?;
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
                            driver.handle.close();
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
                    if provider_version_tx.send((provider, version)).is_ok() {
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
        while let Ok((provider, version)) = self.provider_version_events.try_recv() {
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
        if self.provider_detection_remaining > 0 {
            return;
        }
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
                            path: None,
                            models: crate::model_catalog::fallback_models(provider),
                            agent_presets: crate::model_catalog::fallback_agent_presets(provider),
                        },
                    };
                    if provider_detection_tx.send(probe).is_ok() {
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
            self.provider_model_discoveries.remove(&provider);
        }
    }

    pub(super) fn drain_provider_detection_events(&mut self) -> bool {
        let mut changed = false;
        let mut installed_providers = Vec::new();
        while let Ok(probe) = self.provider_detection_events.try_recv() {
            let provider = probe.provider;
            let installed = probe.installed;
            self.provider_detection_remaining = self.provider_detection_remaining.saturating_sub(1);
            if self.provider_detection_remaining == 0 {
                self.provider_detection_checked_at = Some(Instant::now());
            }
            if let Some(existing) = self
                .probes
                .iter_mut()
                .find(|existing| existing.provider == provider)
            {
                if existing.path != probe.path {
                    self.provider_model_discoveries_pending.remove(&provider);
                }
                if existing.path == probe.path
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
                    *existing = probe;
                }
            } else {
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
        self.save_state(None);
    }

    // A task or window save must never publish a stale copy of the
    // daemon's settings, especially before the first remote refresh.
    pub(super) fn save_with_daemon_settings(&mut self) {
        let error = self
            .daemon
            .update_settings(self.state.daemon_settings())
            .err();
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

    fn checkpoint_capture_pending(&self, session_id: Uuid, turn_count: usize) -> bool {
        self.checkpoint_captures_in_flight
            .contains(&(session_id, turn_count))
            || self
                .pending_checkpoint_captures
                .iter()
                .any(|capture| capture.session_id == session_id && capture.turn_count == turn_count)
    }

    fn ending_checkpoint_pending(&self, session_id: Uuid) -> bool {
        self.state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .and_then(|session| session.turns.last())
            .filter(|turn| turn.status != TurnStatus::Running)
            .is_some_and(|turn| self.checkpoint_capture_pending(session_id, turn.turn_count))
    }

    fn defer_queue_drain(&mut self, session_id: Uuid) {
        if !self.pending_queue_drains.contains(&session_id) {
            self.pending_queue_drains.push(session_id);
        }
    }

    /// Queues the newest finished turn's checkpoint for capture.
    ///
    /// Bookkeeping only. The capture itself is upwards of ten `git`
    /// invocations, one of them a `git add -A` over the whole worktree, and the
    /// hottest caller is the driver-event drain that shares the UI thread with
    /// rendering — so the work belongs to
    /// [`Self::start_pending_checkpoint_captures`], which every caller that
    /// holds a `Context` runs straight after queueing.
    pub(super) fn capture_latest_turn_checkpoint_for(&mut self, session_id: Uuid) {
        let Some((session, turn_count)) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .and_then(|session| {
                session
                    .turns
                    .last()
                    .filter(|turn| turn.status != TurnStatus::Running)
                    .map(|turn| (session, turn.turn_count))
            })
        else {
            return;
        };
        if self.checkpoint_capture_pending(session_id, turn_count) {
            return;
        }
        let Some(project_path) = self
            .workspace_path_for_session(session)
            .map(std::path::Path::to_path_buf)
        else {
            return;
        };
        self.pending_checkpoint_captures
            .push(PendingCheckpointCapture {
                session_id,
                turn_count,
                project_path,
            });
    }

    /// Runs queued turn checkpoints on the background executor.
    ///
    /// A capture lands a frame or many later, and the turn it belongs to may be
    /// gone by then, so the result is matched back by turn count rather than
    /// position. Nothing on screen waits for it: the transcript's rewind
    /// affordance appears when `invalidate_checkpoint_refs` prompts the next
    /// prefetch to notice the new ref.
    pub(super) fn start_pending_checkpoint_captures(&mut self, cx: &mut Context<Self>) {
        for request in std::mem::take(&mut self.pending_checkpoint_captures) {
            let PendingCheckpointCapture {
                session_id,
                turn_count,
                project_path,
            } = request;
            if !self
                .checkpoint_captures_in_flight
                .insert((session_id, turn_count))
            {
                continue;
            }
            let workspace = launcher_client::WorkspaceClient::supervised(&self.daemon);
            cx.spawn(async move |launcher, cx| {
                let captured = cx
                    .background_executor()
                    .spawn({
                        let project_path = project_path.clone();
                        async move {
                            match workspace.request(
                                launcher_client::WorkspaceOperation::CaptureTurn {
                                    cwd: project_path,
                                    session_id,
                                    turn_count,
                                },
                            )? {
                                launcher_client::WorkspaceResult::Checkpoint { checkpoint } => {
                                    Ok(checkpoint)
                                }
                                _ => anyhow::bail!(
                                    "the daemon returned an invalid checkpoint response"
                                ),
                            }
                        }
                    })
                    .await;
                launcher
                    .update(cx, |launcher, cx| {
                        launcher
                            .checkpoint_captures_in_flight
                            .remove(&(session_id, turn_count));
                        let selected = launcher.state.selected_session == Some(session_id);
                        if selected {
                            launcher.sync_transcript_rows();
                        }
                        let previous_kinds = if selected {
                            launcher.transcript_row_kinds.borrow().clone()
                        } else {
                            Vec::new()
                        };
                        let checkpoint = match captured {
                            Ok(checkpoint) => checkpoint,
                            Err(error) => {
                                launcher.show_toast(tr!(
                                    "errors.capture_turn_checkpoint",
                                    error = error
                                ));
                                Checkpoint {
                                    turn_count,
                                    git_ref: checkpoint::checkpoint_ref(session_id, turn_count),
                                    status: CheckpointStatus::Error,
                                    files: Vec::new(),
                                    additions: 0,
                                    deletions: 0,
                                    created_at: unix_time(),
                                }
                            }
                        };
                        launcher.invalidate_checkpoint_refs();
                        let mut attached_turn_id = None;
                        if let Some(session) = launcher.state.session_mut(session_id)
                            && let Some(turn) = session
                                .turns
                                .iter_mut()
                                .find(|turn| turn.turn_count == turn_count)
                        {
                            turn.checkpoint = Some(checkpoint);
                            attached_turn_id = Some(turn.id);
                        }
                        if let Some(turn_id) = attached_turn_id
                            && selected
                        {
                            // Reconcile a standalone card by row identity, then
                            // remeasure the terminal response when the card is
                            // hosted inline before its footer.
                            launcher
                                .splice_transcript_rows_after_visibility_change(&previous_kinds);
                            launcher.remeasure_changed_files(turn_id);
                        }
                        let resume_queue = launcher.pending_queue_drains.contains(&session_id);
                        if resume_queue {
                            launcher.pending_queue_drains.retain(|id| *id != session_id);
                            launcher.drain_queued_message(session_id, cx);
                        }
                        cx.notify();
                        if attached_turn_id.is_some() {
                            // Let the new transcript row paint before SQLite work.
                            // Without this save, a checkpoint that lands after the
                            // turn's final stream save can disappear on relaunch.
                            cx.spawn(async move |launcher, cx| {
                                cx.background_executor().timer(STREAM_FRAME_INTERVAL).await;
                                let _ = launcher
                                    .update(cx, |launcher, _| launcher.save_task_projection());
                            })
                            .detach();
                        }
                    })
                    .ok();
            })
            .detach();
        }
    }

    // A daemon which owns the transcript must own its provider and
    // checkpoint changes as one operation. Keep the local path for older v9.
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
                            Ok(launcher_client::ResponsePayload::SessionForked {
                                session,
                                checkpoint_warning,
                            }) if session.id != session_id => Ok(PreparedResponseFork {
                                committed: true,
                                forked: session,
                                prepared_driver: None,
                                checkpoint_warning,
                            }),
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
            checkpoint_warning,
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
        self.invalidate_checkpoint_refs();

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
        match checkpoint_warning {
            Some(error) => self
                .show_warning_toast(tr!("session.forked_with_checkpoint_warning", error = error)),
            None => self.show_success_toast(tr!("session.forked_from_response")),
        }
        cx.notify();
    }

    pub(super) fn begin_message_edit(
        &mut self,
        action: UserMessageAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let UserMessageAction {
            session_id,
            message_id,
            turn_count,
        } = action;
        if self.active_page.is_some() || self.state.selected_session != Some(session_id) {
            return;
        }
        let Some((message_index, initial_message, attachments)) = self
            .state
            .sessions
            .iter()
            .find(|session| {
                session.id == session_id
                    && session.provider.supports_conversation_rollback()
                    && matches!(session.status, SessionStatus::Idle | SessionStatus::Failed)
            })
            .and_then(|session| {
                let turn = session
                    .turns
                    .iter()
                    .find(|turn| turn.turn_count == turn_count)?;
                session
                    .messages
                    .iter()
                    .enumerate()
                    .find_map(|(index, message)| {
                        (message.id == message_id
                            && message.turn_id == Some(turn.id)
                            && message.role == MessageRole::User)
                            .then(|| {
                                (
                                    index,
                                    message.visible_content().to_owned(),
                                    message.attachments.clone(),
                                )
                            })
                    })
            })
        else {
            self.show_default_toast(tr!("session.message_not_editable"));
            cx.notify();
            return;
        };

        let input = cx.new(|cx| ComposerInput::new(window, cx).padding_x(px(12.0), cx));
        input.update(cx, |input, cx| input.set_content(initial_message, cx));
        cx.subscribe(
            &input,
            |this: &mut Self, _, event: &ComposerEvent, cx| match event {
                ComposerEvent::Submit(prompt) => {
                    this.submit_message_edit_prompt(prompt.clone(), cx)
                }
                // An edited past message resubmits from that point; there is
                // no running turn for it to steer.
                ComposerEvent::SubmitSteer(prompt) => {
                    this.submit_message_edit_prompt(prompt.clone(), cx)
                }
                ComposerEvent::SteerQueued => {}
                ComposerEvent::Edited => cx.notify(),
                ComposerEvent::Focus => {}
                ComposerEvent::BackspaceOnEmpty => {}
            },
        )
        .detach();
        self.message_edit = Some(MessageEdit {
            session_id,
            message_id,
            turn_count,
            input: input.clone(),
            attachments,
        });
        self.hide_toast();
        self.remeasure_transcript_message(message_index);
        self.reveal_transcript_message(message_index);
        let focus_handle = input.read(cx).focus();
        window.focus(&focus_handle, cx);
        cx.notify();
    }

    pub(super) fn cancel_message_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .message_edit
            .as_ref()
            .is_some_and(|edit| self.submission_preparations.contains_key(&edit.session_id))
        {
            return;
        }
        let Some(edit) = self.message_edit.take() else {
            return;
        };
        let message_index = self.selected_session().and_then(|session| {
            session
                .messages
                .iter()
                .position(|message| message.id == edit.message_id)
        });
        if let Some(message_index) = message_index {
            self.remeasure_transcript_message(message_index);
        }
        let focus_handle = self.composer_focus(cx);
        window.focus(&focus_handle, cx);
        cx.notify();
    }

    pub(super) fn submit_message_edit(&mut self, cx: &mut Context<Self>) {
        let prompt = self
            .message_edit
            .as_ref()
            .map(|edit| edit.input.read(cx).content(cx).to_owned())
            .unwrap_or_default();
        self.submit_message_edit_prompt(prompt, cx);
    }

    fn submit_message_edit_prompt(&mut self, prompt: String, cx: &mut Context<Self>) {
        let Some(edit) = self.message_edit.clone() else {
            return;
        };
        if self.submission_preparations.contains_key(&edit.session_id) {
            return;
        }
        // Keyboard submission clears ComposerInput after emitting its event.
        // Use the event's captured value rather than rereading the field; the
        // button path enters here with its own pre-clear content as well.
        let prompt = prompt.trim().to_owned();
        if prompt.is_empty() && edit.attachments.is_empty() {
            self.show_warning_toast(tr!("session.edited_message_empty"));
            cx.notify();
            return;
        }
        let mentions = edit
            .attachments
            .iter()
            .map(|attachment| attachment.mention.clone())
            .collect::<Vec<_>>();
        let provider_prompt = composer::merged_submission(&prompt, &mentions)
            .expect("edited text or retained attachments always form a submission");
        let display_content = (!edit.attachments.is_empty()).then_some(prompt);
        self.start_message_rewind(
            edit.clone(),
            ComposerSubmission {
                queued_message_id: None,
                prompt: provider_prompt,
                display_content,
                attachments: edit.attachments,
            },
            cx,
        );
    }

    fn start_message_rewind(
        &mut self,
        edit: MessageEdit,
        submission: ComposerSubmission,
        cx: &mut Context<Self>,
    ) {
        let session_id = edit.session_id;
        let turn_count = edit.turn_count;
        let retained_turn_count = turn_count.saturating_sub(1);
        let Some(source) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .filter(|session| {
                session
                    .turns
                    .iter()
                    .any(|turn| turn.turn_count == turn_count)
            })
        else {
            self.show_toast(tr!("session.message_unavailable"));
            cx.notify();
            return;
        };
        if self.state.selected_session != Some(session_id) {
            self.show_warning_toast(tr!("session.select_before_rewind"));
            cx.notify();
            return;
        }
        if self.promptless_runtime_starts.contains(&session_id)
            || !matches!(source.status, SessionStatus::Idle | SessionStatus::Failed)
        {
            self.show_warning_toast(tr!("session.stop_before_rewind"));
            cx.notify();
            return;
        }
        let rollback_turns = source.provider_turns_after(retained_turn_count);
        if !source.provider.supports_conversation_rollback()
            || (rollback_turns > 0 && source.provider_cursor.is_none())
        {
            self.show_toast(tr!(
                "session.provider_cannot_rewind",
                provider = source.provider.display_name()
            ));
            cx.notify();
            return;
        }
        let Some(project_path) = self
            .workspace_path_for_session(&source)
            .map(std::path::Path::to_path_buf)
        else {
            self.show_toast(tr!("errors.task_project_not_found"));
            cx.notify();
            return;
        };
        let authority = self.history_authority();
        let expected_tail_id = source.turns.last().map(|turn| turn.id);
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
        let driver = self
            .runtimes
            .get(&session_id)
            .map(|runtime| runtime.driver.clone());
        let needs_binary = authority.is_none()
            && rollback_turns > 0
            && (matches!(source.provider, ProviderKind::Amp)
                || (source.provider == ProviderKind::OpenCode && driver.is_none())
                || (source.provider == ProviderKind::Grok && retained_turn_count > 0));
        let binary = needs_binary
            .then(|| {
                self.probes
                    .iter()
                    .find(|probe| probe.provider == source.provider)
                    .and_then(|probe| probe.path.clone())
            })
            .flatten();
        if needs_binary && binary.is_none() {
            self.show_toast(tr!(
                "errors.provider_not_found",
                provider = source.provider.display_name()
            ));
            cx.notify();
            return;
        }
        let driver_start = if authority.is_none()
            && rollback_turns > 0
            && matches!(
                source.provider,
                ProviderKind::Codex
                    | ProviderKind::DeepSeek
                    | ProviderKind::OhMyPi
                    | ProviderKind::Pi
            )
            && driver.is_none()
        {
            match self.driver_start_request_for_session(&source, project_path.clone()) {
                Ok(request) => Some(request),
                Err(error) => {
                    self.show_toast(error.to_string());
                    cx.notify();
                    return;
                }
            }
        } else {
            None
        };
        let previous_status = source.status;
        let previous_turn_count = source.turns.len();
        let provider = source.provider;
        let provider_cursor = source.provider_cursor.clone();
        let session_title = source.display_title().to_owned();
        let cursor_source = matches!(provider, ProviderKind::Antigravity | ProviderKind::Cursor)
            .then(|| source.clone());
        let edited_message_id = edit.message_id;
        let Some(edited_message_index) = source
            .turns
            .iter()
            .find(|turn| turn.turn_count == turn_count)
            .and_then(|turn| {
                source.messages.iter().position(|message| {
                    message.id == edited_message_id
                        && message.turn_id == Some(turn.id)
                        && message.role == MessageRole::User
                })
            })
        else {
            self.show_toast(tr!("session.message_unavailable"));
            cx.notify();
            return;
        };
        let request = MessageRewindRequest {
            workspace_client: launcher_client::WorkspaceClient::supervised(&self.daemon),
            session_id,
            provider,
            provider_cursor,
            session_title,
            cursor_source,
            previous_turn_count,
            project_path,
            retained_turn_count,
            rollback_turns,
            provider_turn_count,
            provider_resume_at,
            binary,
            driver,
            driver_start,
        };

        // Optimistically leave edit mode and show the replacement bubble at
        // accept time. The main composer switches to its non-cancellable
        // spinner while every Git, process, native transcript, and provider
        // operation runs off the UI thread. Failure restores both the original
        // bubble and this edit input.
        let original_message = self.state.session_mut(session_id).and_then(|session| {
            let message = session
                .messages
                .iter_mut()
                .find(|message| message.id == edited_message_id)?;
            let original = message.clone();
            message.content = submission.prompt.clone();
            message.display_content = submission.display_content.clone();
            message.attachments = submission.attachments.clone();
            session.status = SessionStatus::Connecting;
            session.updated_at = unix_time();
            Some(original)
        });
        let Some(original_message) = original_message else {
            self.show_toast(tr!("session.message_unavailable"));
            cx.notify();
            return;
        };
        self.message_edit = None;
        self.clear_session_unread(session_id);
        self.submission_preparations
            .insert(session_id, submission.clone());
        self.hide_toast();
        self.remeasure_transcript_message(edited_message_index);
        cx.notify();

        cx.spawn(async move |launcher, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if let Some(client) = authority {
                        match client.request(
                            session_id,
                            Uuid::nil(),
                            launcher_client::Command::RewindSessionToMessage {
                                turn_count,
                                expected_tail_id,
                            },
                        ) {
                            Ok(launcher_client::ResponsePayload::SessionRewound {
                                session,
                                cleanup_warning,
                            }) if session.id == session_id => Ok(PreparedMessageRewind {
                                authoritative: Some(session),
                                prepared_driver: None,
                                provider_rewind_cursor: None,
                                claude_fork: None,
                                reset_native_session: false,
                                cleanup_error: cleanup_warning,
                            }),
                            Ok(_) => Err(tr!("session.message_unavailable")),
                            Err(e) => Err(e.to_string()),
                        }
                    } else {
                        perform_message_rewind(request)
                    }
                })
                .await;
            let _ = launcher.update(cx, move |launcher, cx| {
                launcher.finish_message_rewind(
                    edit,
                    submission,
                    edited_message_id,
                    original_message,
                    previous_status,
                    result,
                    cx,
                );
            });
        })
        .detach();
    }

    fn finish_message_rewind(
        &mut self,
        edit: MessageEdit,
        submission: ComposerSubmission,
        edited_message_id: Uuid,
        original_message: Message,
        previous_status: SessionStatus,
        result: Result<PreparedMessageRewind, String>,
        cx: &mut Context<Self>,
    ) {
        let session_id = edit.session_id;
        let turn_count = edit.turn_count;
        if self.submission_preparations.remove(&session_id).is_none() {
            return;
        }
        let selected = self.state.selected_session == Some(session_id);
        let prepared = match result {
            Ok(prepared) => prepared,
            Err(error) => {
                if let Some(session) = self.state.session_mut(session_id) {
                    if let Some(message) = session
                        .messages
                        .iter_mut()
                        .find(|message| message.id == edited_message_id)
                    {
                        *message = original_message;
                    }
                    if session.status == SessionStatus::Connecting {
                        session.status = previous_status;
                    }
                }
                if selected && self.message_edit.is_none() {
                    self.message_edit = Some(edit.clone());
                }
                if selected
                    && let Some(message_index) = self.selected_session().and_then(|session| {
                        session
                            .messages
                            .iter()
                            .position(|message| message.id == edited_message_id)
                    })
                {
                    self.remeasure_transcript_message(message_index);
                }
                self.show_toast(error);
                cx.notify();
                return;
            }
        };
        let PreparedMessageRewind {
            authoritative,
            provider_rewind_cursor,
            claude_fork,
            mut prepared_driver,
            reset_native_session,
            cleanup_error,
        } = prepared;
        let retained_turn_count = turn_count.saturating_sub(1);
        let Some(provider) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(|session| session.provider)
        else {
            return;
        };
        if selected {
            self.sync_transcript_rows();
        }
        let previous_kinds = if selected {
            self.transcript_row_kinds.borrow().clone()
        } else {
            Vec::new()
        };
        let remote_rewind = authoritative.is_some();
        if let Some(restored) = authoritative {
            // The server has already truncated and persisted the projection.
            // Re-running the legacy edit would erase remapped provider cursors.
            if let Some(session) = self.state.sessions.iter_mut().find(|s| s.id == session_id) {
                *session = restored;
            }
        } else if let Some(session) = self.state.session_mut(session_id) {
            if let Some(fork) = &claude_fork {
                for turn in session.turns.iter_mut().take(retained_turn_count) {
                    if let Some(remapped) = turn
                        .provider_resume_at
                        .as_ref()
                        .and_then(|message_id| fork.message_ids.get(message_id))
                        .cloned()
                    {
                        turn.provider_resume_at = Some(remapped);
                    }
                }
                session.provider_cursor = Some(fork.cursor.clone());
            } else if reset_native_session {
                session.provider_cursor = None;
            } else if let Some(cursor) = provider_rewind_cursor.clone() {
                session.provider_cursor = Some(cursor);
            }
            session.truncate_after_turn(retained_turn_count);
            session.status = SessionStatus::Idle;
        }

        if let Some(prepared) = prepared_driver.as_mut() {
            // Startup announces the source cursor before a cold driver-backed
            // rollback finishes. It is stale now; do not let it overwrite the
            // rewound cursor after this driver is installed.
            while prepared.events.try_recv().is_ok() {}
        }
        if let Some(prepared) = prepared_driver {
            self.install_prepared_driver(session_id, prepared);
        }
        if remote_rewind
            || claude_fork.is_some()
            || reset_native_session
            || (matches!(
                provider,
                ProviderKind::Amp
                    | ProviderKind::Antigravity
                    | ProviderKind::Cursor
                    | ProviderKind::DeepSeek
                    | ProviderKind::OpenCode
                    | ProviderKind::Grok
            ) && provider_rewind_cursor.is_some())
        {
            // Headless drivers retain their original native session ID. Recreate
            // them lazily so the next prompt resumes the fork instead.
            if let Some(runtime) = self.runtimes.remove(&session_id) {
                runtime.driver.close();
            }
            self.mark_background_work_lost(session_id);
        } else if let Some(runtime) = self.runtimes.get_mut(&session_id) {
            runtime
                .pending_events
                .retain(|event| matches!(event, DriverEvent::BackgroundWork(_)));
            runtime.stream_remeasure_pending = false;
            runtime.stream_phase = None;
            runtime.pending_permission = None;
            runtime.pending_user_input = None;
            runtime.pending_computer_approval = None;
        }
        self.invalidate_checkpoint_refs();
        if self
            .message_edit
            .as_ref()
            .is_some_and(|current| current.session_id == session_id)
        {
            self.message_edit = None;
        }
        if selected {
            self.activities_expanded.clear();
            self.clear_expanded_activities();
            self.expanded_turns.clear();
            self.expanded_changed_files.clear();
            self.transcript_control_focuses.borrow_mut().clear();
            self.splice_transcript_rows_after_visibility_change(&previous_kinds);
            self.show_toast(match cleanup_error {
                None => tr!("session.rewound", turn = turn_count),
                Some(error) => tr!(
                    "session.rewound_with_stale_refs",
                    turn = turn_count,
                    error = error
                ),
            });
        }
        cx.notify();
        self.submit_submission_for_session(session_id, submission, cx);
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
                session_is_reapable(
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
        runtime.options_generation = runtime.options_generation.wrapping_add(1);
        let generation = runtime.options_generation;
        let driver = runtime.driver.clone();
        cx.spawn(async move |launcher, cx| {
            let applied = cx
                .background_executor()
                .spawn(async move { driver.apply_options(options) })
                .await;
            let _ = launcher.update(cx, |launcher, cx| {
                let is_current = launcher
                    .runtimes
                    .get(&session_id)
                    .is_some_and(|runtime| runtime.options_generation == generation);
                if is_current && !applied {
                    launcher.reset_session_runtime(session_id);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn driver_start_request_for_session(
        &self,
        session: &AgentSession,
        cwd: PathBuf,
    ) -> anyhow::Result<DriverStartRequest> {
        let binary = self
            .probes
            .iter()
            .find(|probe| probe.provider == session.provider)
            .and_then(|probe| probe.path.clone())
            .ok_or_else(|| {
                anyhow::anyhow!(tr!(
                    "errors.provider_not_found",
                    provider = session.provider.display_name()
                ))
            })?;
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
        let workspace = session.workspace.clone();
        let next_turn_count = session.turns.len() + 1;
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
                        workspace,
                        Some(driver_start),
                        session_id,
                        &naming_prompt,
                        next_turn_count,
                        false,
                    )
                })
                .await;
            let _ = launcher.update(cx, move |launcher, cx| {
                launcher.finish_goal_runtime_start(session_id, prepared, cx);
            });
        })
        .detach();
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
        let PreparedSubmission {
            workspace,
            checkpoint_warning: _,
            driver,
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
                prepared.handle.close();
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
                    prepared.handle.close();
                    self.drain_pending_goal_operations(session_id);
                } else {
                    // Install drains the pending operations itself.
                    self.install_prepared_driver(session_id, prepared);
                }
            }
            None => self.drain_pending_goal_operations(session_id),
            Some(Err(error)) => {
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
                controls_changed_at: Instant::now(),
                driver: prepared.handle,
                options_generation: 0,
                events: prepared.events,
                pending_events: VecDeque::new(),
                pending_steers: VecDeque::new(),
                stream_phase: None,
                park_announced: false,
                stream_remeasure_pending: false,
                pending_permission: None,
                pending_user_input: None,
                pending_computer_approval: None,
                computer_use_previews: Vec::new(),
                computer_session_grants: HashSet::new(),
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
        if session.is_busy() {
            // While the agent is working, Enter queues a follow-up instead of
            // refusing the message. The queue drains once the turn settles.
            self.enqueue_follow_up_submission(session.id, submission, cx);
            return;
        }
        self.submit_submission_for_session(session.id, submission, cx);
    }

    /// Deliver a steering message into the running turn. Providers without a
    /// live-turn transport (or a session that is not actively working) fall
    /// back to queueing a follow-up.
    pub(super) fn steer_composer_submission(
        &mut self,
        submission: ComposerSubmission,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.selected_session().cloned() else {
            return;
        };
        if !session.is_busy() {
            self.submit_composer_submission(submission, cx);
            return;
        }
        // A turn that has not reached the provider yet cannot be steered; the
        // driver reports the outcome asynchronously via SteerAccepted or
        // SteerRejected once it is handed off.
        if !self.session_can_steer(&session) {
            self.enqueue_follow_up_submission(session.id, submission, cx);
            return;
        }
        let provider_prompt = self.resolve_skill_submission(session.provider, &submission.prompt);
        if let Some(runtime) = self.runtimes.get_mut(&session.id) {
            runtime.driver.steer(provider_prompt);
            runtime.pending_steers.push_back(submission);
        } else {
            self.enqueue_follow_up_submission(session.id, submission, cx);
        }
        cx.notify();
    }

    pub(super) fn session_can_steer(&self, session: &AgentSession) -> bool {
        session_has_active_provider_turn(session)
            && self
                .runtimes
                .get(&session.id)
                .is_some_and(|runtime| runtime.driver.supports_steer())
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
        submission.prompt = submission.prompt.trim().to_owned();
        if submission.prompt.is_empty() {
            return;
        }
        if let Some(session) = self.state.session_mut(session_id) {
            session
                .queued_messages
                .push(submission.into_queued_message());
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
        if !self.composer.read(cx).content(cx).is_empty() || !self.composer_attachments.is_empty() {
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
        self.save();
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
            || self.ending_checkpoint_pending(session_id)
            // Messages parked behind a promptless provider start stay
            // queued until that runtime installs.
            || self.promptless_runtime_starts.contains(&session_id)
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
        if self.ending_checkpoint_pending(session_id) {
            self.enqueue_follow_up_submission(session_id, submission, cx);
            self.defer_queue_drain(session_id);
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
        let prompt = submission.prompt.clone();
        let human_prompt = submission.human_prompt();
        let next_turn_count = session.turns.len() + 1;
        let project_id = session.project_id;
        let workspace = session.workspace.clone();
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
            self.restore_paused_submission(session_id, submission, cx);
            self.show_toast(tr!("errors.prepare_task_project_not_found"));
            cx.notify();
            return;
        };
        // Keep the normal send path when the user already had the warning
        // in view. Queued work and private projectless chats run unattended.
        let needs_rollback_notice = selected
            && submission.queued_message_id.is_none()
            && !project.is_projectless()
            && !matches!(workspace, SessionWorkspace::NewWorktree { .. })
            && !self.show_rollback_notice();
        // Busy is visible before any Git work begins. The separate transient
        // set keeps this non-cancellable phase visually distinct from a
        // connecting provider, whose runtime already has a working Stop path.
        //
        // The turn also begins now, not once preparation settles: the sent
        // message and its working indicator belong in the transcript the
        // moment the submission is accepted — a first prompt otherwise leaves
        // the empty state on screen for as long as a `git add -A` takes.
        // Preparation failure unwinds the turn and restores the prompt.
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
            self.expanded_changed_files.clear();
            self.transcript_control_focuses.borrow_mut().clear();
            self.message_edit = None;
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

        let preparation_prompt = human_prompt;
        let workspace_client = launcher_client::WorkspaceClient::supervised(&self.daemon);
        cx.spawn(async move |launcher, cx| {
            let prepared = cx
                .background_executor()
                .spawn(async move {
                    prepare_submission(
                        workspace_client,
                        project,
                        workspace,
                        driver_start,
                        session_id,
                        &preparation_prompt,
                        next_turn_count,
                        needs_rollback_notice,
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
            return;
        }
        let selected = self.state.selected_session == Some(session_id);
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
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
                let notice = error.downcast_ref::<MissingRollbackNotice>();
                if let Some(MissingRollbackNotice(path)) = notice {
                    // Capture supersedes an older or still-pending branch
                    // query. Publish the notice without another scan.
                    self.branch_snapshots.invalidate(path);
                    if let Query::Missing(token) = self.branch_snapshots.read(path) {
                        self.branch_snapshots.fulfill(token, Ok(None));
                    }
                }
                if selected {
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
                if notice.is_some() {
                    self.show_warning_toast(error.to_string());
                } else {
                    self.show_toast(tr!("errors.create_worktree", error = error));
                }
                cx.notify();
                return;
            }
        };
        let PreparedSubmission {
            workspace,
            checkpoint_warning,
            driver: prepared_driver,
        } = prepared;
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
            self.submission_preparations.remove(&session_id);
            cx.notify();
            return;
        }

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
        self.invalidate_checkpoint_refs();
        if let Some(runtime) = self.runtimes.get_mut(&session_id) {
            runtime
                .pending_events
                .retain(|event| matches!(event, DriverEvent::BackgroundWork(_)));
            runtime.pending_steers.clear();
            runtime.stream_remeasure_pending = false;
            runtime.stream_phase = None;
            runtime.pending_permission = None;
            runtime.pending_user_input = None;
            runtime.pending_computer_approval = None;
            runtime.last_active_at = Instant::now();
        }
        // The transcript already shows the turn — the prompt message, its
        // anchor, and the working indicator all landed at accept time. Only
        // preparation's own output surfaces here.
        if selected && let Some(warning) = checkpoint_warning {
            self.show_warning_toast(warning);
        }
        let provider = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(|session| session.provider)
            .unwrap_or(self.state.last_provider);
        // Provider syntax resolves here, at the seam between the transcript
        // and the transport. The user message keeps the typed slash form,
        // while templates expand and skills adopt provider-native syntax.
        // Claude's commands pass through untouched; its CLI owns expansion.
        let prompt = submission.prompt;
        let driver_prompt = self.resolve_provider_submission(provider, &prompt);
        // The turn and its user message landed at accept time. Their ids go
        // with the prompt so every other client attached to the runtime
        // mirrors the same rows instead of minting its own.
        let (turn_id, message_id) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(submitted_prompt_identity)
            .unwrap_or((None, None));
        let mut failed_to_start = false;
        match driver {
            Ok(driver) => driver.prompt(driver_prompt, turn_id, message_id),
            Err(error) => {
                failed_to_start = true;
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
        if failed_to_start {
            self.capture_latest_turn_checkpoint_for(session_id);
            self.start_pending_checkpoint_captures(cx);
        }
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
        // A finished turn asks for a checkpoint from a handler with no
        // `Context`; this is where that `git` work leaves the UI thread.
        self.start_pending_checkpoint_captures(cx);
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
        while let Ok((generation, probe)) = self.provider_probe_events.try_recv() {
            if self.provider_model_discoveries_pending.get(&probe.provider) != Some(&generation) {
                continue;
            }
            self.provider_model_discoveries_pending
                .remove(&probe.provider);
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
        while let Ok(result) = self.computer_permission_events.try_recv() {
            self.computer_permission_request_pending = false;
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
                let background_event = matches!(event, DriverEvent::BackgroundWork(_));
                let background_output_delta = matches!(
                    event,
                    DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta { .. })
                );
                force_save |= matches!(
                    event,
                    DriverEvent::Connected { .. }
                        | DriverEvent::AgentPresetSelected(_)
                        | DriverEvent::AutoTitleUpdated(_)
                        | DriverEvent::Permission { .. }
                        | DriverEvent::PromptSubmitted { .. }
                        | DriverEvent::SteerAccepted { .. }
                        | DriverEvent::SteerRejected { .. }
                        | DriverEvent::TurnFinished { .. }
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
                if matches!(event, DriverEvent::RuntimeEventCursorAdvanced(_)) {
                    // Persist replay progress, but an acknowledgement alone
                    // changes no rows (including after background output).
                    persisted_state_changed = true;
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
                    DriverEvent::BackgroundWork(_) => "background_work",
                    DriverEvent::PromptSubmitted { .. } => "prompt",
                    DriverEvent::RuntimeEventCursorAdvanced(_) => "cursor",
                    _ => "driver_other",
                };
                let started = Instant::now();
                keep_runtime &= self.handle_driver_event(session_id, &mut runtime, event, true, cx);
                timer.driver_event(kind, started.elapsed());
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
            if keep_runtime {
                self.runtimes.insert(session_id, runtime);
            }
            changed |= runtime_changed || background_changed;
            persisted_state_changed |= runtime_changed;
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
                if self.ending_checkpoint_pending(session_id) {
                    self.defer_queue_drain(session_id);
                } else {
                    self.drain_queued_message(session_id, cx);
                }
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
    count: usize,
}

impl DrainTimer {
    fn new() -> Self {
        Self {
            last: Instant::now(),
            slowest: ("", Duration::ZERO),
            handler: ("", Duration::ZERO),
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

    fn driver_event(&mut self, name: &'static str, elapsed: Duration) {
        self.count += 1;
        if elapsed > self.handler.1 {
            self.handler = (name, elapsed);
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
        if self.count > 0 {
            event.source = Some(self.handler.0);
            event.handler_ms = Some(self.handler.1.as_millis() as u64);
        }
        event.emit();
    }
}

#[cfg(test)]
mod checkpoint_notice_tests {
    use super::*;
    use launcher_client::WorkspaceResult;

    #[test]
    fn only_unannounced_missing_rollback_pauses_submission() {
        let path = Path::new("/remote/project");
        let missing = || Ok(WorkspaceResult::Bool { value: false });
        let pause = pre_turn_checkpoint_warning(missing(), path, true).unwrap_err();
        assert_eq!(
            pause.downcast_ref::<MissingRollbackNotice>().unwrap().0,
            path
        );
        assert!(
            pre_turn_checkpoint_warning(missing(), path, false)
                .unwrap()
                .is_none()
        );
        for result in [WorkspaceResult::Bool { value: true }, WorkspaceResult::Ack] {
            assert!(
                pre_turn_checkpoint_warning(Ok(result), path, true)
                    .unwrap()
                    .is_none()
            );
        }
        let error = anyhow::anyhow!("snapshot failed");
        assert!(
            pre_turn_checkpoint_warning(Err(error), path, true)
                .unwrap()
                .unwrap()
                .contains("snapshot failed")
        );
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
    fn late_checkpoint_preserves_the_next_turn_and_its_pending_approval() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        let first = session.begin_turn("before reconnect");
        session.finish_active_turn(TurnStatus::Completed);
        let checkpoint = Checkpoint {
            turn_count: session.turns[0].turn_count,
            git_ref: "refs/launcher/checkpoint".into(),
            status: CheckpointStatus::Ready,
            files: Vec::new(),
            additions: 1,
            deletions: 0,
            created_at: unix_time(),
        };
        let second = session.begin_turn("queued follow-up");
        session.status = SessionStatus::Waiting;
        let cursor = crate::model::RuntimeEventCursor {
            runtime_id: Uuid::new_v4(),
            epoch: Uuid::new_v4(),
            sequence: 17,
        };
        session.runtime_event_cursor = Some(cursor);
        assert!(!merge_published_checkpoint(
            &mut session,
            Uuid::new_v4(),
            checkpoint.clone()
        ));
        assert!(merge_published_checkpoint(
            &mut session,
            first,
            checkpoint.clone()
        ));
        assert!(!merge_published_checkpoint(
            &mut session,
            first,
            checkpoint.clone()
        ));
        assert_eq!(session.turns[0].checkpoint, Some(checkpoint));
        assert!(session.turns[1].checkpoint.is_none());
        assert_eq!(session.active_turn_id(), Some(second));
        assert_eq!(session.status, SessionStatus::Waiting);
        assert_eq!(session.runtime_event_cursor, Some(cursor));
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
